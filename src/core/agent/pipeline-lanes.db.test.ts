/**
 * Parallel plan-item lanes through the REAL walker: `PipelineManager.createAndRun`
 * against an embedded database and a real git repository, with one stub — the
 * stage worker (`spawnWorker`), which writes files into the directory it was
 * given and answers like a stage would. Assertions are on what the run left
 * behind: plan-item rows, lane state, the run branch, the run log.
 */
import { execFileSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterAll, beforeAll, beforeEach, describe, expect, test, vi } from 'vitest';
import type { AgentContext } from '@/core/types';

const rand = (n: number) => randomBytes(n).toString('hex');
process.env.MASTER_KEY ??= `test-master-${rand(24)}`;
process.env.JWT_SECRET ??= `test-jwt-${rand(24)}`;
process.env.SESSION_SECRET ??= `test-session-${rand(24)}`;
process.env.LOG_LEVEL ??= 'error';

const userId = '44444444-4444-4444-8444-444444444444';
const scratch = mkdtempSync(join(tmpdir(), 'octipus-lanes-'));
const gateLog = join(scratch, 'gate.log');
process.env.OCTIPUS_WORKTREES_DIR = join(scratch, 'worktrees');

const QA_PASS = [
  '```json',
  '{"passed": true, "issues": [], "feedback": "Implement: ran the item end to end.",',
  ' "whatIDidNotCheck": ["performance under load"], "confidence": "high"}',
  '```',
].join('\n');

interface PlannedItem { title: string; touches?: string[] | null; dependsOn?: string[]; parallel?: 'auto' | 'serial' }
interface Call { stage: string; item: string; cwd: string; lane: unknown; files: string[] }

let manager: import('./pipeline-manager').PipelineManager;
let queryRaw: (sql: string) => Promise<{ rows: Record<string, unknown>[] }>;
let executeRaw: (sql: string) => Promise<unknown>;
let sessionId: string;
let repo: string;
let plan: PlannedItem[];
let calls: Call[];
/** Runs inside the stubbed worker, given the item title and the worktree it works in. */
let work: (stage: string, item: string, cwd: string, call: number) => Promise<string | undefined>;
/** Item title → what the human answers for a stage approval in that item's lane. */
let approvals: Record<string, Array<{ approved: boolean; response?: string; reason?: string }>>;
let approvalItems: string[];

const git = (cwd: string, ...args: string[]) => execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.com', ...args], { cwd, encoding: 'utf8' }).trim();

beforeAll(async () => {
  process.env.STORAGE_MODE = 'embedded';
  process.env.DATA_DIR = join(scratch, 'data');
  const pg = await import('@/db/postgres');
  await pg.initializeDb();
  queryRaw = pg.queryRaw as typeof queryRaw;
  executeRaw = pg.executeRaw as typeof executeRaw;
  const { runMigrations } = await import('@/db/migrate');
  await runMigrations();
  const { seedSession, seedUsers } = await import('@/test-helpers/multiuser-fixtures');
  await seedUsers([{ id: userId, username: 'lanes-user' }]);
  sessionId = (await seedSession({ userId, channelId: 'lanes-1' })).id;

  const steps = [
    { name: 'Plan', topic: 'architecture', producesPlan: true, promptTemplate: 'plan: {{description}}' },
    { name: 'Implement', topic: 'coding', loopOverPlan: true, promptTemplate: 'implement: {{description}}' },
    { name: 'Review', topic: 'review', loopOverPlan: true, promptTemplate: 'review: {{description}}' },
    { name: 'QA', runsCommands: true, topic: 'qa', loopOverPlan: true, stageType: 'qa_validation', maxRetries: 2, promptTemplate: 'qa: {{description}}' },
  ];
  await executeRaw(`INSERT INTO pipeline_templates (user_id, name, is_preset, steps) VALUES (NULL, 'lanes-fixture', true, '${JSON.stringify(steps)}'::jsonb)`);
  // The plan sign-off: the loop head adopts its first body step's approval (body stages never ask).
  const gated = steps.map(step => step.name === 'Implement' ? { ...step, requiresApproval: true } : step);
  await executeRaw(`INSERT INTO pipeline_templates (user_id, name, is_preset, steps) VALUES (NULL, 'lanes-approval', true, '${JSON.stringify(gated)}'::jsonb)`);

  // R4: a QA verify command, run by the pipeline: it logs where it ran and what it saw.
  const verified = steps.map(step => step.name === 'QA' ? { ...step, verifyCommand: `node gate.mjs ${gateLog}` } : step);
  await executeRaw(`INSERT INTO pipeline_templates (user_id, name, is_preset, steps) VALUES (NULL, 'lanes-verify', true, '${JSON.stringify(verified)}'::jsonb)`);

  const { PipelineManager } = await import('./pipeline-manager');
  manager = new PipelineManager();
  const { getAgentService } = await import('./index');
  const service = getAgentService();
  vi.spyOn(service, 'requestApproval').mockImplementation((async (_summary: string, _question: string, context: AgentContext) => {
    const { pipelineRepository } = await import('@/db/repositories/pipeline-repository');
    const laneId = context.metadata?.pipelineLane;
    const pipelineId = laneId ? (await queryRaw(`SELECT pipeline_id FROM plan_items WHERE id = '${String(laneId)}'`)).rows[0]?.pipeline_id : undefined;
    const title = laneId ? (await pipelineRepository.getPlanItems(String(pipelineId))).find(item => item.id === laneId)?.title ?? '' : '';
    approvalItems.push(title);
    return approvals[title]?.shift() ?? { approved: true, response: 'Approve' };
  }) as never);
  vi.spyOn(service, 'spawnWorker').mockImplementation((async (
    _role: string, _input: string, _ctx: unknown, context: AgentContext & { stageName?: string },
    options?: { onTokens?: (n: number) => void; onCounters?: (c: import('@/core/swarm/receipt').SideEffectCounters) => void },
  ) => {
    const stage = context.stageName ?? '';
    const pipelineId = String(context.metadata?.pipelineId);
    const { pipelineRepository } = await import('@/db/repositories/pipeline-repository');
    if (stage === 'Plan') {
      const ids = plan.map(() => crypto.randomUUID());
      await pipelineRepository.addPlanItems(plan.map((item, ordinal) => ({ id: ids[ordinal], pipelineId, ordinal, title: item.title,
        touches: item.touches === undefined ? [`${item.title}.txt`] : item.touches, parallel: item.parallel ?? 'auto',
        dependsOn: (item.dependsOn ?? []).map(title => ids[plan.findIndex(other => other.title === title)]) })));
      return `planned ${plan.length}`;
    }
    const laneId = String(context.metadata?.pipelineLane ?? '');
    const item = (await pipelineRepository.getPlanItems(pipelineId)).find(row => row.id === laneId)?.title
      ?? /CURRENT PLAN ITEM \(#\d+\): (.+)/.exec(_input)?.[1] ?? '';
    const cwd = String(context.metadata?.worktreePath ?? '');
    const n = calls.filter(call => call.stage === stage && call.item === item).length;
    calls.push({ stage, item, cwd, lane: context.metadata?.pipelineLane, files: cwd ? readdirSync(cwd).filter(f => !f.startsWith('.')).sort() : [] });
    options?.onTokens?.(10);
    options?.onCounters?.({ filesChanged: 1, commandsRun: 1, toolCalls: 1, toolErrors: 0, approvalsRequired: 0, approvalsDenied: 0, autoApproved: 0, permissionDenials: 0, byName: {} });
    // Serial stages (no lane) work in the session's project, never in the test runner's cwd.
    const out = await work(stage, item, cwd || repo, n);
    if (out !== undefined) return out;
    return stage === 'QA' ? QA_PASS : `${stage} ${item} ok`;
  }) as never);
});

afterAll(async () => {
  vi.restoreAllMocks();
  const pg = await import('@/db/postgres');
  await pg.closeDb?.();
  rmSync(scratch, { recursive: true, force: true });
});

beforeEach(async () => {
  repo = mkdtempSync(join(scratch, 'repo-'));
  git(repo, 'init', '-q', '-b', 'main');
  writeFileSync(join(repo, 'README.md'), 'base\n');
  git(repo, 'add', '-A');
  git(repo, 'commit', '-q', '-m', 'base');
  await executeRaw(`UPDATE sessions SET context = '${JSON.stringify({ devMode: true, projectPath: repo })}'::jsonb WHERE id = '${sessionId}'`);
  calls = [];
  approvals = {};
  approvalItems = [];
  plan = [{ title: 'alpha' }, { title: 'beta' }];
  work = async (stage, item, cwd) => {
    if (stage === 'Implement') writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
    return undefined;
  };
});

async function run(template = 'lanes-fixture', maxParallelItems = 2) {
  return manager.createAndRun('orch-lanes', sessionId, userId, 'lanes test', template, 'do the items',
    { userId, sessionId, agentId: 'orch-lanes', attended: true } as unknown as AgentContext, { maxParallelItems });
}

async function items(pipelineId: string) {
  const { pipelineRepository } = await import('@/db/repositories/pipeline-repository');
  return pipelineRepository.getPlanItems(pipelineId);
}

async function status(pipelineId: string) {
  return String((await queryRaw(`SELECT status FROM pipelines WHERE id = '${pipelineId}'`)).rows[0]?.status);
}

async function laneEvents(pipelineId: string) {
  const { rows } = await queryRaw(`SELECT payload FROM run_events WHERE event = 'lane' AND payload->>'pipelineId' = '${pipelineId}' ORDER BY seq`);
  return rows.map(row => (typeof row.payload === 'string' ? JSON.parse(row.payload) : row.payload) as Record<string, unknown>);
}

describe('R3: each item works in its own worktree', () => {
  test('two items run side by side, each stage sees only its own changes, and both merge into the run branch', async () => {
    let release!: () => void;
    const both = new Promise<void>(resolve => { release = resolve; });
    let started = 0;
    work = async (stage, item, cwd) => {
      if (stage === 'Implement') {
        writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
        // Parallel, not one after the other: each waits until the other has started.
        if (++started === 2) release();
        await Promise.race([both, new Promise(resolve => setTimeout(resolve, 5_000))]);
      }
      return undefined;
    };
    const { pipelineId } = await run();
    expect(await status(pipelineId)).toBe('completed');
    expect(started).toBe(2);
    const testing = calls.filter(call => call.stage === 'Review');
    expect(testing.map(call => [call.item, call.files])).toEqual(expect.arrayContaining([
      ['alpha', ['README.md', 'alpha.txt']],
      ['beta', ['README.md', 'beta.txt']],
    ]));
    expect(new Set(calls.filter(call => call.stage !== 'Plan').map(call => call.cwd)).size).toBe(2);
    for (const call of calls) expect(call.cwd.startsWith(join(scratch, 'worktrees'))).toBe(true);
    expect((await items(pipelineId)).map(item => item.status)).toEqual(['done', 'done']);
    expect(readFileSync(join(repo, 'alpha.txt'), 'utf8')).toBe('alpha\n');
    expect(readFileSync(join(repo, 'beta.txt'), 'utf8')).toBe('beta\n');
    // Merged lanes leave no worktree behind.
    for (const call of calls) expect(existsSync(call.cwd)).toBe(false);
    const decisions = (await laneEvents(pipelineId)).map(event => event.decision);
    expect(decisions.filter(d => d === 'lane_merged')).toHaveLength(2);
  });
});

describe('R4: a wrong independence declaration ends in a conflict, a serial requeue, and green', () => {
  test('two items both append to the same file; the second is requeued alone and finishes', async () => {
    writeFileSync(join(repo, 'log.txt'), 'start\n');
    git(repo, 'add', '-A');
    git(repo, 'commit', '-q', '-m', 'log');
    work = async (stage, item, cwd, n) => {
      if (stage !== 'Implement') return undefined;
      const log = join(cwd, 'log.txt');
      // Second pass of the requeued item: resolve the conflict left in its tree.
      writeFileSync(log, n === 0 ? `start\n${item}\n` : 'start\nalpha\nbeta\n');
      return undefined;
    };
    const { pipelineId } = await run();
    expect(await status(pipelineId)).toBe('completed');
    expect((await items(pipelineId)).map(item => item.status)).toEqual(['done', 'done']);
    expect(readFileSync(join(repo, 'log.txt'), 'utf8')).toBe('start\nalpha\nbeta\n');
    const requeued = (await laneEvents(pipelineId)).filter(event => event.decision === 'lane_requeued_serial');
    expect(requeued).toHaveLength(1);
    expect(requeued[0]).toMatchObject({ touchesDeclarationWrong: true });
    expect(git(repo, 'status', '--porcelain')).toBe('');
  });
});

describe('R5: approvals, failures and decisions stop only their own lane', () => {
  test('the plan sign-off is asked before the lanes; a QA escalation nobody answers blocks only that lane, and resume continues it from its stage', async () => {
    approvals = { alpha: [{ approved: false, reason: 'Approval timed out' }] };
    let alphaPasses = false;
    work = async (stage, item, cwd) => {
      if (stage === 'Implement') writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
      if (stage === 'QA' && item === 'alpha' && !alphaPasses) {
        return ['```json', '{"passed": false, "issues": ["alpha is wrong"], "feedback": "Implement: alpha is wrong",', ' "whatIDidNotCheck": [], "confidence": "high"}', '```'].join('\n');
      }
      return undefined;
    };
    const first = await run('lanes-approval');
    // The plan once (no lane), then alpha's escalation in alpha's lane only.
    expect(approvalItems).toEqual(['', 'alpha']);
    const after = await items(first.pipelineId);
    expect(after.map(item => item.status)).toEqual(['pending', 'done']);
    expect(after[0].lane).toMatchObject({ state: 'blocked', stage: 'QA' });
    expect(after[0].lane?.block?.reason).toMatch(/QA failed after 2 attempts/);
    expect(existsSync(after[0].lane!.worktree!.path)).toBe(true);
    // The run waits for the user; it did not fail.
    expect(await status(first.pipelineId)).toBe('paused');
    const betaCalls = calls.filter(call => call.item === 'beta').length;
    const alphaImplements = calls.filter(call => call.item === 'alpha' && call.stage === 'Implement').length;

    alphaPasses = true;
    // Recovery review has its own suite; here only the lanes after it are under test.
    const { actionRecovery } = await import('@/core/action-recovery');
    const review = vi.spyOn(actionRecovery, 'reviewPipeline').mockResolvedValue();
    try { await manager.resume(first.pipelineId); } finally { review.mockRestore(); }
    expect(await status(first.pipelineId)).toBe('completed');
    expect((await items(first.pipelineId)).map(item => item.status)).toEqual(['done', 'done']);
    expect(calls.filter(call => call.item === 'beta')).toHaveLength(betaCalls);
    // Continued from its saved stage (QA): Implement did not run again.
    expect(calls.filter(call => call.item === 'alpha' && call.stage === 'Implement')).toHaveLength(alphaImplements);
    expect(readFileSync(join(repo, 'alpha.txt'), 'utf8')).toBe('alpha\n');
  });

  test('a stage error fails only its lane; the sibling merges and the run pauses instead of failing', async () => {
    let runStatusWhileBetaWorked = '';
    work = async (stage, item, cwd) => {
      if (stage === 'Implement' && item === 'alpha') throw new Error('provider refused the request');
      if (stage === 'Implement') writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
      if (stage === 'QA' && item === 'beta') {
        // alpha has failed by now; the run must still be running for beta.
        const owner = `SELECT pipeline_id FROM plan_items WHERE lane->'worktree'->>'path' = '${cwd}'`;
        for (let i = 0; i < 100; i++) {
          const blocked = await queryRaw(`SELECT 1 FROM plan_items WHERE pipeline_id = (${owner}) AND title = 'alpha' AND lane->>'state' = 'blocked'`);
          if (blocked.rows.length) break;
          await new Promise(resolve => setTimeout(resolve, 50));
        }
        runStatusWhileBetaWorked = String((await queryRaw(`SELECT status FROM pipelines WHERE id = (${owner})`)).rows[0]?.status);
      }
      return undefined;
    };
    const { pipelineId } = await run();
    expect(runStatusWhileBetaWorked).toBe('running');
    expect(await status(pipelineId)).toBe('paused');
    const after = await items(pipelineId);
    expect(after.map(item => item.status)).toEqual(['pending', 'done']);
    expect(after[0].lane?.state).toBe('blocked');
    expect(after[0].lane?.block?.reason).toMatch(/provider refused/);
  });

  test('a refused spawn (global agent cap) is a wait: no visit, no retry spent, the run completes', async () => {
    const { ConcurrencyLimitError } = await import('@/core/errors/concurrency-limit');
    let refused = 0;
    work = async (stage, item, cwd) => {
      if (stage === 'Implement' && item === 'alpha' && refused === 0) { refused++; throw new ConcurrencyLimitError(10); }
      if (stage === 'Implement') writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
      return undefined;
    };
    const { pipelineId } = await run();
    expect(refused).toBe(1);
    expect(await status(pipelineId)).toBe('completed');
    const visits = await queryRaw(`SELECT name, visits FROM pipeline_nodes WHERE pipeline_id = '${pipelineId}' AND name = 'Implement'`);
    expect(Number(visits.rows[0].visits)).toBe(2);
    expect((await items(pipelineId)).every(item => !item.lane?.block)).toBe(true);
  });
});

describe('R1: declared order through the walker', () => {
  test('an item depending on another starts only after it merged', async () => {
    plan = [{ title: 'alpha' }, { title: 'beta', dependsOn: ['alpha'] }];
    work = async (stage, item, cwd) => {
      if (stage === 'Implement') writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
      return undefined;
    };
    const { pipelineId } = await run();
    expect(await status(pipelineId)).toBe('completed');
    // beta's worktree was cut after alpha merged: it already holds alpha's file.
    const betaImplement = calls.find(call => call.item === 'beta' && call.stage === 'Implement')!;
    expect(betaImplement.files).toContain('alpha.txt');
  });
});

describe('R8: maxParallelItems 1 is the serial walker', () => {
  test('no lane state, no worktree, items in plan order', async () => {
    const { pipelineId } = await run('lanes-fixture', 1);
    expect(await status(pipelineId)).toBe('completed');
    const after = await items(pipelineId);
    expect(after.map(item => [item.status, item.lane])).toEqual([['done', null], ['done', null]]);
    expect(calls.every(call => call.cwd === '' && call.lane === undefined)).toBe(true);
    expect(calls.filter(call => call.stage === 'Implement').map(call => call.item)).toEqual(['alpha', 'beta']);
    expect(await laneEvents(pipelineId)).toEqual([]);
  });
});

describe('a lane worker that leaves its branch (re-review C)', () => {
  test('switched branch and detached HEAD: nothing merges, both lanes block, the unexpected HEAD is kept', async () => {
    work = async (stage, item, cwd) => {
      if (stage !== 'Implement') return undefined;
      writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
      if (item === 'alpha') git(cwd, 'checkout', '-q', '-b', 'alpha-elsewhere');
      else { git(cwd, 'checkout', '-q', '--detach'); git(cwd, 'add', '-A'); git(cwd, 'commit', '-q', '-m', 'detached beta'); }
      return undefined;
    };
    const base = git(repo, 'rev-parse', 'HEAD');
    const { pipelineId } = await run();
    expect(await status(pipelineId)).toBe('paused');
    const after = await items(pipelineId);
    expect(after.map(item => [item.status, item.lane?.state])).toEqual([['pending', 'blocked'], ['pending', 'blocked']]);
    expect(after[0].lane?.block?.reason).toMatch(/no longer on .* \(refs\/heads\/alpha-elsewhere\); nothing committed/);
    expect(after[1].lane?.block?.reason).toMatch(/no longer on .* \(detached\); nothing committed, HEAD .* kept as /);
    expect(git(repo, 'rev-parse', 'HEAD')).toBe(base);
    expect(git(repo, 'rev-parse', 'alpha-elsewhere')).toBe(base);
    expect(git(repo, 'log', '-1', '--format=%s', `${after[1].lane!.worktree!.branch}-unexpected`)).toBe('detached beta');
  });

  test('a skipped lane on a switched branch: its cleanup commits nothing onto that branch and keeps the worktree', async () => {
    work = async (stage, item, cwd) => {
      if (stage !== 'Implement') return undefined;
      writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
      if (item === 'beta') {
        git(cwd, 'checkout', '-q', '-b', 'beta-elsewhere');
        await executeRaw(`UPDATE plan_items SET status = 'skipped' WHERE lane->'worktree'->>'path' = '${cwd}'`);
      }
      return undefined;
    };
    const base = git(repo, 'rev-parse', 'HEAD');
    const { pipelineId } = await run();
    expect(await status(pipelineId)).toBe('completed');
    expect((await items(pipelineId)).map(item => item.status)).toEqual(['done', 'skipped']);
    expect(git(repo, 'rev-parse', 'beta-elsewhere')).toBe(base);
    const betaCwd = calls.find(call => call.item === 'beta')!.cwd;
    expect(existsSync(betaCwd)).toBe(true);
    expect(git(betaCwd, 'status', '--porcelain')).toContain('beta.txt');
  });
});

describe('user skips and run settings', () => {
  test('a skip is re-read before every lane stage: the lane stops at once, nothing merges, its worktree goes', async () => {
    work = async (stage, item, cwd) => {
      if (stage !== 'Implement') return undefined;
      writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
      if (item === 'beta') await executeRaw(`UPDATE plan_items SET status = 'skipped' WHERE lane->'worktree'->>'path' = '${cwd}'`);
      return undefined;
    };
    const { pipelineId } = await run();
    expect(await status(pipelineId)).toBe('completed');
    expect((await items(pipelineId)).map(item => item.status)).toEqual(['done', 'skipped']);
    expect(calls.filter(call => call.item === 'beta').map(call => call.stage)).toEqual(['Implement']);
    expect(existsSync(join(repo, 'beta.txt'))).toBe(false);
    expect(existsSync(calls.find(call => call.item === 'beta')!.cwd)).toBe(false);
  });

  test('a token pool and lane count changed while running survive a walker write of metadata read before (R6, #6)', async () => {
    const { pipelineRepository } = await import('@/db/repositories/pipeline-repository');
    let statusWhileChanged = '';
    work = async (stage, item, cwd) => {
      if (stage === 'Implement') writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
      if (stage === 'Review' && item === 'alpha') {
        // Changed while the run is actually running, between a stale read and its write-back.
        const id = String((await queryRaw(`SELECT pipeline_id FROM plan_items WHERE lane->'worktree'->>'path' = '${cwd}'`)).rows[0]?.pipeline_id);
        statusWhileChanged = await status(id);
        const stale = (await pipelineRepository.findById(id))!.metadata ?? {};
        await pipelineRepository.setRunSettings(id, { tokenBudget: 999_999, maxParallelItems: 3 });
        await (manager as unknown as { updatePipeline: (id: string, data: object) => Promise<void> }).updatePipeline(id, { metadata: { ...stale, note: 'walker write' } });
      }
      return undefined;
    };
    const { pipelineId } = await run();
    expect(statusWhileChanged).toBe('running');
    expect(await status(pipelineId)).toBe('completed');
    const after = (await pipelineRepository.findById(pipelineId))!;
    expect(after.metadata).toMatchObject({ tokenBudget: 999_999, note: 'walker write' });
    expect(after.maxParallelItems).toBe(3);
    // Per-item token counts are added atomically and kept the same way.
    expect(Object.values(after.metadata?.tokensByItem as Record<string, number>)).toEqual([30, 30]);
  });

  test('plan__add_items validates dependsOn and touches (R1)', async () => {
    const { pipelineId } = await run();
    const { PlanTool } = await import('@/tools/plan');
    const plan = new PlanTool();
    await plan.initialize();
    const add = (items: unknown[]) => plan.getTool('add_items')!.execute({ items }, { id: 'plan-test', userId, sessionId, metadata: { pipelineId } } as never) as Promise<Record<string, unknown>>;
    expect(await add([{ title: 'gamma', dependsOn: ['no such item'] }])).toMatchObject({ error: expect.stringMatching(/Unknown dependsOn reference/) });
    expect(await add([{ title: 'gamma', touches: ['/etc/passwd'] }])).toMatchObject({ error: expect.stringMatching(/repository-relative/) });
    expect(await add([{ title: 'gamma', touches: ['../outside'] }])).toMatchObject({ error: expect.stringMatching(/escapes/) });
    expect(await add([{ title: 'gamma', parallel: 'sometimes' }])).toMatchObject({ error: expect.stringMatching(/parallel must be/) });
    const ok = await add([{ title: 'gamma', touches: ['./src//g/'] }, { title: 'delta', dependsOn: ['gamma'] }]);
    expect(ok).toMatchObject({ added: 2 });
    const rows = await items(pipelineId);
    const gamma = rows.find(row => row.title === 'gamma')!;
    expect(gamma.touches).toEqual(['src/g']);
    expect(rows.find(row => row.title === 'delta')!.dependsOn).toEqual([gamma.id]);
  });
});

describe('review fixes through the walker', () => {
  test('post-merge gates run the body verify command on the merged run branch after every merge, never in a lane worktree (#3)', async () => {
    writeFileSync(join(repo, 'gate.mjs'), "import { appendFileSync, readdirSync } from 'node:fs';\n" +
      "appendFileSync(process.argv[2], JSON.stringify({ cwd: process.cwd(), files: readdirSync('.').filter(f => f.endsWith('.txt')).sort() }) + '\\n');\n");
    git(repo, 'add', '-A');
    git(repo, 'commit', '-q', '-m', 'gate');
    rmSync(gateLog, { force: true });
    const { getPermissionManager } = await import('@/security/permissions');
    await getPermissionManager().setPermission(userId, 'shell', 'execute', 'ALLOW');
    const { pipelineId } = await run('lanes-verify');
    expect(await status(pipelineId)).toBe('completed');
    const runs = readFileSync(gateLog, 'utf8').trim().split('\n').map(line => JSON.parse(line) as { cwd: string; files: string[] });
    const { realpathSync } = await import('node:fs');
    expect(runs.map(entry => realpathSync(entry.cwd))).toEqual([realpathSync(repo), realpathSync(repo)]);
    expect(runs[0].files).toHaveLength(1);
    expect(runs[1].files).toEqual(['alpha.txt', 'beta.txt']);
  });

  test('lowering maxParallelItems to 1 before resume keeps the saved lanes: the blocked one continues from its stage in its worktree (#4)', async () => {
    approvals = { alpha: [{ approved: false, reason: 'Approval timed out' }] };
    let alphaPasses = false;
    work = async (stage, item, cwd) => {
      if (stage === 'Implement') writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
      if (stage === 'QA' && item === 'alpha' && !alphaPasses) {
        return ['```json', '{"passed": false, "issues": ["alpha is wrong"], "feedback": "Implement: alpha is wrong",', ' "whatIDidNotCheck": [], "confidence": "high"}', '```'].join('\n');
      }
      return undefined;
    };
    const first = await run('lanes-approval');
    expect(await status(first.pipelineId)).toBe('paused');
    const worktree = (await items(first.pipelineId))[0].lane!.worktree!.path;
    const { pipelineRepository } = await import('@/db/repositories/pipeline-repository');
    await pipelineRepository.setRunSettings(first.pipelineId, { maxParallelItems: 1 });
    const alphaImplements = calls.filter(call => call.item === 'alpha' && call.stage === 'Implement').length;
    alphaPasses = true;
    calls = [];
    // A restart: a fresh manager resumes the run.
    const { PipelineManager } = await import('./pipeline-manager');
    const { actionRecovery } = await import('@/core/action-recovery');
    const review = vi.spyOn(actionRecovery, 'reviewPipeline').mockResolvedValue();
    try { await new PipelineManager().resume(first.pipelineId); } finally { review.mockRestore(); }
    expect(await status(first.pipelineId)).toBe('completed');
    expect((await items(first.pipelineId)).map(item => item.status)).toEqual(['done', 'done']);
    expect(calls.filter(call => call.item === 'alpha' && call.stage === 'Implement')).toHaveLength(0);
    expect(calls.filter(call => call.item === 'alpha').every(call => call.cwd === worktree)).toBe(true);
  });

  test('a run-wide budget pause from one lane pauses the run; the lane is not blocked and its active sibling stops too (#7)', async () => {
    const message = 'Explicit supervised goal token budget exhausted. Checkpoint preserved; update the goal budget to continue.';
    let betaAt = '';
    work = async (stage, item, cwd) => {
      if (stage === 'Implement') writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
      if (stage === 'Implement' && item === 'beta') betaAt = 'implement';
      if (stage === 'Review' && item === 'alpha') {
        for (let i = 0; i < 100 && !betaAt; i++) await new Promise(resolve => setTimeout(resolve, 20));
        const error = new Error(message);
        error.name = 'CompanionBudgetWaitError';
        throw error;
      }
      return undefined;
    };
    const { pipelineId } = await run();
    expect(betaAt).toBe('implement');
    expect(await status(pipelineId)).toBe('paused');
    expect(String((await queryRaw(`SELECT summary FROM pipelines WHERE id = '${pipelineId}'`)).rows[0]?.summary)).toBe(message);
    const after = await items(pipelineId);
    expect(after[0].lane?.state).not.toBe('blocked');
    expect(after[0].lane?.block).toBeUndefined();
    // The sibling did not finish and merge on a run whose budget gate fired.
    expect(after[1].status).not.toBe('done');
  });

  test('a lane writing back stale metadata keeps the stored pause request and another lane\'s approval prompt (#6)', async () => {
    const { pipelineId } = await run();
    const { pipelineRepository } = await import('@/db/repositories/pipeline-repository');
    const { laneScope } = await import('./pipeline-manager');
    const update = (manager as unknown as { updatePipeline: (id: string, data: object) => Promise<void> }).updatePipeline.bind(manager);
    const scope = (holdsApproval: boolean) => ({ pipelineId, itemId: 'x', worktree: { id: 'lane-x', path: repo, branch: 'b', baseSha: 'c', repoRoot: repo },
      holdsApproval, progress: async () => {} });
    // Interleaving: lane B reads, then the user pauses and lane A opens its prompt, then lane B writes back.
    const stale = (await pipelineRepository.findById(pipelineId))!.metadata ?? {};
    await executeRaw(`UPDATE pipelines SET metadata = metadata || '{"pauseRequested": true, "pendingApproval": {"requestId": "r-A"}}'::jsonb WHERE id = '${pipelineId}'`);
    await laneScope.run(scope(false), () => update(pipelineId, { metadata: { ...stale, note: 'lane B' } }));
    expect((await pipelineRepository.findById(pipelineId))!.metadata).toMatchObject({ note: 'lane B', pauseRequested: true, pendingApproval: { requestId: 'r-A' } });
    // The lane holding the prompt clears it.
    const { pendingApproval: _held, ...cleared } = (await pipelineRepository.findById(pipelineId))!.metadata ?? {};
    await laneScope.run(scope(true), () => update(pipelineId, { metadata: cleared }));
    expect((await pipelineRepository.findById(pipelineId))!.metadata?.pendingApproval).toBeUndefined();
  });
});

describe('a halt reaches a lane queued on the merge lane', () => {
  const release = join(scratch, 'gate-release');
  const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));

  /** alpha holds the merge lane in its post-merge gate; beta passes its body and queues; then `halt`; then the gate is released. */
  async function haltWhileBetaQueued(halt: (pipelineId: string) => Promise<unknown>): Promise<string> {
    writeFileSync(join(repo, 'gate.mjs'), "import { appendFileSync, existsSync } from 'node:fs';\nappendFileSync(process.argv[2], 'gate\\n');\n" +
      `while (!existsSync(${JSON.stringify(release)})) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 50);\n`);
    git(repo, 'add', '-A');
    git(repo, 'commit', '-q', '-m', 'gate');
    rmSync(gateLog, { force: true });
    rmSync(release, { force: true });
    const { getPermissionManager } = await import('@/security/permissions');
    await getPermissionManager().setPermission(userId, 'shell', 'execute', 'ALLOW');
    work = async (stage, item, cwd) => {
      if (stage === 'Implement' && item === 'beta') for (let i = 0; i < 500 && !existsSync(gateLog); i++) await sleep(20);
      if (stage === 'Implement') writeFileSync(join(cwd, `${item}.txt`), `${item}\n`);
      return undefined;
    };
    const running = run('lanes-verify');
    for (let i = 0; i < 500 && !calls.some(call => call.stage === 'QA' && call.item === 'beta'); i++) await sleep(20);
    await sleep(500); // beta's body returned: it waits behind alpha's gate
    const pipelineId = String((await queryRaw('SELECT id FROM pipelines ORDER BY created_at DESC LIMIT 1')).rows[0]?.id);
    await halt(pipelineId);
    writeFileSync(release, '');
    await running;
    return pipelineId;
  }

  async function expectBetaHeld(pipelineId: string) {
    const beta = (await items(pipelineId))[1];
    expect(beta.status).not.toBe('done');
    expect(beta.lane).toMatchObject({ mergeState: 'none', passedOutput: expect.any(String) });
    expect(beta.lane?.preMerge).toBeUndefined();
    expect(existsSync(join(repo, 'beta.txt'))).toBe(false);
    expect(git(repo, 'log', '--format=%s')).not.toContain('beta');
  }

  test('a user stop: beta never merges', async () => {
    const pipelineId = await haltWhileBetaQueued(id => manager.stop(id, { userId, event: 'test_stop' }));
    expect(await status(pipelineId)).toBe('stopped');
    await expectBetaHeld(pipelineId);
  }, 60_000);

  test('a run-wide budget pause: beta never merges', async () => {
    const message = 'Explicit supervised goal token budget exhausted. Checkpoint preserved; update the goal budget to continue.';
    const pipelineId = await haltWhileBetaQueued(id => executeRaw(`UPDATE pipelines SET status = 'paused', summary = '${message}' WHERE id = '${id}'`));
    expect(await status(pipelineId)).toBe('paused');
    await expectBetaHeld(pipelineId);
  }, 60_000);

  test('a pause request no lane consumed yet pauses the run, beta never merges, and resume merges it once without its body', async () => {
    const pipelineId = await haltWhileBetaQueued(id => manager.pause(id));
    expect(await status(pipelineId)).toBe('paused');
    expect((await queryRaw(`SELECT metadata->'pauseRequested' AS p FROM pipelines WHERE id = '${pipelineId}'`)).rows[0]?.p ?? null).toBeNull();
    await expectBetaHeld(pipelineId);
    calls = [];
    const { actionRecovery } = await import('@/core/action-recovery');
    const review = vi.spyOn(actionRecovery, 'reviewPipeline').mockResolvedValue();
    try { await manager.resume(pipelineId); } finally { review.mockRestore(); }
    expect(await status(pipelineId)).toBe('completed');
    expect((await items(pipelineId)).map(item => item.status)).toEqual(['done', 'done']);
    expect(calls.filter(call => call.item === 'beta')).toHaveLength(0);
    expect(readFileSync(join(repo, 'beta.txt'), 'utf8')).toBe('beta\n');
    expect(git(repo, 'log', '--format=%s').split('\n').filter(subject => subject.includes('beta'))).toHaveLength(1);
  }, 60_000);
});
