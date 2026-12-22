/** Item 45: real Node backend, fake provider, and a fresh disposable Postgres per mode.
 * Run from conformance/: tsx --tsconfig tsconfig.json --import ./node-reference/scripts/md-loader.mjs --test test/background-workers.integration.ts
 * Kept outside *.test.ts so the unit-only harness lane stays container-free.
 */
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { performance } from 'node:perf_hooks';
import test from 'node:test';

process.env.CONFORMANCE_TARGET = 'node';
delete process.env.CONFORMANCE_START_CMD;
const { startStack } = await import('../src/run.ts');
const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

for (const mode of ['off', 'unset'] as const) {
  test(`workers ${mode}: health, auth, job claims and scheduled hooks`, { timeout: 180_000 }, async (t) => {
    const label = `qa45-${mode}`;
    const started = performance.now();
    const stack = await startStack(label, {
      LOG_LEVEL: 'debug',
      ...(mode === 'off' ? { OCTIPUS_BACKGROUND_WORKERS: 'off' } : {}),
    });
    t.after(() => stack.cleanup());
    const sql = (statement: string) => execFileSync('docker', [
      'exec', stack.db.container, 'psql', '-U', 'postgres', '-d', 'octipus_test',
      '-v', 'ON_ERROR_STOP=1', '-At', '-c', statement,
    ], { encoding: 'utf8' }).trim();
    t.diagnostic(`startup_ms=${Math.round(performance.now() - started)}`);

    const durations: number[] = [];
    for (let i = 0; i < 20; i++) {
      const before = performance.now();
      const response = await fetch(`${stack.backend.origin}/api/health`, { signal: AbortSignal.timeout(5000) });
      assert.equal(response.status, 200);
      await response.arrayBuffer();
      durations.push(performance.now() - before);
    }
    durations.sort((a, b) => a - b);
    t.diagnostic(`health_requests=20 p50_ms=${durations[9].toFixed(2)} p95_ms=${durations[18].toFixed(2)}`);
    const denied = await fetch(`${stack.backend.origin}/api/tasks`, { signal: AbortSignal.timeout(5000) });
    assert.equal(denied.status, 401, 'worker flag must preserve endpoint authentication');
    await denied.arrayBuffer();

    await stack.backend.stop();
    sql(`INSERT INTO users (id, username) VALUES ('00000000-0000-4000-8000-000000000045', 'qa45');
      INSERT INTO background_jobs (kind, status, user_id, title, created_at, updated_at) VALUES
      ('learning','queued','00000000-0000-4000-8000-000000000045','qa45-queued', now(), now()),
      ('learning','running','00000000-0000-4000-8000-000000000045','qa45-stale', now()-interval '1 hour', now()-interval '1 hour');
      INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, next_run_at)
      VALUES ('00000000-0000-4000-8000-000000000045','qa45-due','schedule',
      '{"cronExpression":"* * * * *","timezone":"UTC"}','notify','{}', now()-interval '5 minutes');`);
    const state = () => JSON.parse(sql(`SELECT json_build_object(
      'jobs', (SELECT json_object_agg(title,status) FROM background_jobs WHERE title LIKE 'qa45-%'),
      'executions', (SELECT count(*) FROM hook_executions),
      'due', (SELECT next_run_at < now() FROM hooks WHERE name='qa45-due'))`)) as {
        jobs: Record<string, string>; executions: number; due: boolean;
      };
    const initial = state();
    await stack.restartBackend();
    assert.equal((await fetch(`${stack.backend.origin}/api/health`, { signal: AbortSignal.timeout(5000) })).status, 200);
    if (mode === 'off') {
      assert.deepEqual(initial.jobs, { 'qa45-queued': 'queued', 'qa45-stale': 'running' });
      assert.equal(initial.executions, 0);
      assert.equal(initial.due, true);
      // Observe beyond the 60-second cron interval, checking every second.
      const deadline = performance.now() + 65_000;
      do {
        assert.deepEqual(state(), initial, 'off mode must leave queued/stale jobs and due hooks untouched');
        await pause(1000);
      } while (performance.now() < deadline);
      assert.deepEqual(state(), initial);
    } else {
      // Positive control: malformed learning payload fails after the worker claims it;
      // a due notification hook must execute on the next cron tick.
      const deadline = performance.now() + 90_000;
      let observed = state();
      while ((observed.jobs['qa45-queued'] === 'queued' || observed.executions === 0) && performance.now() < deadline) {
        await pause(500);
        observed = state();
      }
      assert.equal(observed.jobs['qa45-queued'], 'error', JSON.stringify(observed));
      assert.equal(observed.jobs['qa45-stale'], 'interrupted', JSON.stringify(observed));
      assert.ok(observed.executions > 0, JSON.stringify(observed));
      assert.equal(observed.due, false);
    }
    await stack.backend.stop();
    const log = readFileSync(new URL(`../runs/backend-${label}-node.log`, import.meta.url), 'utf8');
    if (mode === 'off') {
      assert.match(log, /OCTIPUS_BACKGROUND_WORKERS=off: cron, monitors, companion, job queues and role heartbeats are not started/);
      assert.doesNotMatch(log, /Starting cron loop|Cron tick failed|Monitor tick failed/);
    } else {
      assert.doesNotMatch(log, /OCTIPUS_BACKGROUND_WORKERS=off:/);
      assert.match(log, /Starting cron loop/);
    }
    t.diagnostic(`final_state=${JSON.stringify(state())}`);
  });
}
