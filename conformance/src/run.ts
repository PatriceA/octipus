/**
 * Differential conformance runner.
 *
 *   tsx src/run.ts record [outDir]   run every scenario against the target, write recordings (default runs/<target>)
 *   tsx src/run.ts baseline          record the Node baseline into baseline/
 *   tsx src/run.ts compare [runDir]  diff runDir (or a fresh recording of the target) against baseline/; exit 1 on any diff
 *
 * Env: CONFORMANCE_TARGET=node|rust|… (default node), CONFORMANCE_START_CMD (shell command starting the backend;
 * required for targets other than node and rust; rust defaults to scripts/start-rust-front.sh after a release
 * build of the front), CONFORMANCE_STORAGE=embedded (rust only: the front runs STORAGE_MODE=embedded and owns the
 * bundled Postgres, plan item 4g; default: a docker Postgres), CONFORMANCE_ONLY=name,name (subset; order is kept and earlier state-setting scenarios are
 * still the caller's job), CONFORMANCE_KEEP=1 (leave the work dir for inspection).
 */
import { stackWorkName } from './work-root.ts';
import { type ChildProcess, execFileSync, spawn } from 'node:child_process';
import { createWriteStream, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer, type Socket } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { compareDirs } from './compare.ts';
import { attachEmbedded, type Database, type DbState, PSQL_ENV, removeStrayContainers, snapshot, startDatabase } from './db.ts';
import { pinExecutables, SYSTEM_PATH } from './executables.ts';
import { type FakeProvider, type ProviderScript, startFakeProvider } from './fake-provider.ts';
import { NODE_REF } from './node-reference.ts';
import { canonicalWsFrames, type NormalizeContext, normalize, RULES, runReplacements, sortRows, sortUnorderedArrays } from './normalize.ts';
import { beginRecording, endRecording, installRecorder, unrecordedFetch } from './recorder.ts';
import { SCENARIOS } from './scenarios.ts';

const HERE = resolve(import.meta.dirname, '..');
const REPO = resolve(HERE, '..');
const target = process.env.CONFORMANCE_TARGET ?? 'node';
const embedded = process.env.CONFORMANCE_STORAGE === 'embedded';
if (embedded && target !== 'rust') throw new Error('CONFORMANCE_STORAGE=embedded needs CONFORMANCE_TARGET=rust');

// README "Recording on another date": with a clock shift every Node install started here (the backend under test
// and peer installs such as the federation host) runs on the same shifted clock as the harness.
const CLOCK_SHIFT = process.env.CONFORMANCE_CLOCK_SHIFT_MS;
const SHIFT_IMPORT = CLOCK_SHIFT ? ` --import "${HERE}/scripts/shift-clock.mjs"` : '';
// Node runs only as the frozen reference (scripts/node-reference.sh), from its root as the baseline was recorded.
const NODE_START = `cd "${NODE_REF}" && exec "${NODE_REF}/node_modules/.bin/tsx" --import "${NODE_REF}/scripts/md-loader.mjs"${SHIFT_IMPORT} "${NODE_REF}/src/index.ts"`;

function startCommand(): string {
  if (process.env.CONFORMANCE_START_CMD) return process.env.CONFORMANCE_START_CMD;
  if (target === 'node') return NODE_START;
  if (target === 'rust') {
    // The backend PATH holds no cargo. Build both binaries here so the native MCP capability can find its sibling.
    execFileSync('cargo', ['build', '--release', '--bin', 'octipus', '--bin', 'octipus-mcp'], { cwd: join(REPO, 'rust'), stdio: 'inherit' });
    return `"${HERE}/scripts/start-rust-front.sh"`;
  }
  throw new Error(`CONFORMANCE_TARGET=${target} needs CONFORMANCE_START_CMD (a shell command that starts the backend; it receives API_PORT, DATABASE_URL, … in its environment)`);
}

function loadScript(name: string): ProviderScript {
  const path = join(HERE, 'scenarios', `${name}.json`);
  if (!existsSync(path)) throw new Error(`provider script ${path} does not exist`);
  return JSON.parse(readFileSync(path, 'utf8')) as ProviderScript;
}

async function freePort(): Promise<number> {
  const srv = createServer();
  await new Promise<void>((r) => srv.listen(0, '127.0.0.1', r));
  const { port } = srv.address() as { port: number };
  await new Promise<void>((r) => srv.close(() => r()));
  return port;
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** Deterministic secrets: runs must be comparable, and nothing here protects real data. */
const FIXED_SECRET = (label: string) => Buffer.from(`conformance-${label}`.padEnd(32, '.')).toString('hex').slice(0, 64);

interface Backend { proc: ChildProcess; origin: string; stop(): Promise<void> }

async function startBackend(env: Record<string, string>, logPath: string, port: number, command: string): Promise<Backend> {
  // fd 3: lifeline whose write end only this runner holds; scripts/start-rust-front.sh stops its processes on EOF,
  // so a backend in its own session never outlives a runner killed without running stop() (5d990e53).
  const proc = spawn('sh', ['-c', command], { cwd: REPO, env, detached: true, stdio: ['ignore', 'pipe', 'pipe', 'pipe'] });
  const lifeline = proc.stdio[3] as Socket;
  lifeline.unref();
  proc.once('exit', () => lifeline.destroy());
  const log = createWriteStream(logPath);
  proc.stdout?.pipe(log);
  proc.stderr?.pipe(log);
  const origin = `http://127.0.0.1:${port}`;
  const stop = async () => {
    if (proc.exitCode !== null || proc.pid === undefined) return;
    const exited = new Promise((r) => proc.once('exit', r));
    try { process.kill(-proc.pid, 'SIGTERM'); } catch { return; }
    const killed = await Promise.race([exited.then(() => true), sleep(10_000).then(() => false)]);
    if (!killed) try { process.kill(-proc.pid, 'SIGKILL'); } catch { /* already gone */ }
  };
  const deadline = Date.now() + 180_000;
  while (Date.now() < deadline) {
    if (proc.exitCode !== null) throw new Error(`backend exited with ${proc.exitCode} before it was ready; see ${logPath}`);
    try {
      if ((await fetch(`${origin}/api/health/ready`, { signal: AbortSignal.timeout(1000) })).ok) return { proc, origin, stop };
    } catch { /* still booting */ }
    await sleep(500);
  }
  await stop();
  throw new Error(`backend not ready after 180s; see ${logPath}`);
}

/**
 * Pin the daily backup to the backend's boot. The backup (src/core/backup/service.ts, `maybeRunScheduledBackup`)
 * runs on the boot cron tick, since a fresh HOME has no `last-scheduled.json`, and again on the first tick after every
 * `backup.hour`:00, 02:00 under TZ=UTC. The baseline holds the boot run: pg_dump is not pinned (executables.ts), so it
 * fails before any admin exists to be told (51-admin-recording `lastRun`). A run that crosses 02:00 starts a second
 * one once the scenarios made admins and adds a `backup_failed` notification to every later recording (29-swarm-flow
 * `notifications.count` 0 vs 1). Once the boot run wrote `last-run.json`, a marker in the far future makes every
 * later slot count as done; `last-run.json`, and so the recorded `lastRun`, stays. Settings are untouched.
 */
export async function pinScheduledBackup(home: string, timeoutMs = 30_000, runtime = target): Promise<void> {
  // Only Node runs this scheduler (the Rust front starts Node with the same HOME). A custom CONFORMANCE_START_CMD
  // backend need not write Node's backup status files, so it is left alone.
  if (runtime !== 'node' && runtime !== 'rust') return;
  const root = join(home, '.octipus', 'backups');
  const deadline = Date.now() + timeoutMs;
  while (!existsSync(join(root, 'last-run.json'))) {
    if (Date.now() > deadline) throw new Error(`the boot backup run wrote no ${join(root, 'last-run.json')} within ${timeoutMs / 1000}s`);
    await sleep(100);
  }
  writeFileSync(join(root, 'last-scheduled.json'), JSON.stringify({ at: '9999-12-31T00:00:00.000Z' }), { mode: 0o600 });
}

/**
 * Wait until background work has settled: the DB snapshot and the provider log stay unchanged for `quietMs`.
 * After model activity, or any request to `/api/skills` (`GET /api/skills/:id` queues a usage tick,
 * src/api/routes/skills.ts), the window must outlast the backend's slowest debounced writer (the skill usage
 * tracker flushes 5 s later, src/skills/usage-tracker.ts), hence 6 s then and 1.5 s otherwise; a shorter
 * window lets the tick land in whichever later scenario happens to be settling. Note and task requests get the
 * long window too: a note save, a task-created note and a to-do sync defer the note re-index by
 * INDEX_DEBOUNCE_MS = 5 s (src/core/knowledge/notes.ts scheduleReindex), which then writes index_backlog rows.
 */
async function settle(db: Database, ctx: NormalizeContext, provider: FakeProvider, previous: DbState | undefined, quietMs: number): Promise<DbState> {
  const sig = (s: DbState) => Object.entries(s.tables).map(([t, v]) => `${t}:${v.sha}`).join(',');
  let last = snapshot(db, ctx, previous);
  let calls = provider.log.length;
  let quietSince = Date.now();
  const deadline = Date.now() + 90_000;
  while (Date.now() < deadline) {
    await sleep(750);
    const next = snapshot(db, ctx, previous);
    if (sig(next) !== sig(last) || provider.log.length !== calls) quietSince = Date.now();
    else if (Date.now() - quietSince >= quietMs) return next;
    last = next;
    calls = provider.log.length;
  }
  process.stderr.write('[runner] DB did not settle within 90s; recording the last snapshot\n');
  return last;
}

export interface Stack {
  work: string;
  provider: FakeProvider;
  db: Database;
  backend: Backend;
  port: number;
  /** Restart with the same isolated environment and database, for boot-recovery regressions. */
  restartBackend(): Promise<void>;
  /** Stop the backend, the provider and the database; remove the work dir unless CONFORMANCE_KEEP is set. */
  cleanup(): Promise<void>;
}

/**
 * Literal per-run values of peer installs a scenario starts (a federation host's origin, instance id, key),
 * added to the run's replacements from the scenario that pushed them on.
 */
export const peerReplace: Array<[string, string]> = [];

/**
 * Start the backend under test (`target`) against a throwaway Postgres and the fake provider, with the fixed,
 * workstation-independent environment every recording uses. Shared by `record` and the full-stack web E2E
 * runner (`fullstack.ts`). `extraEnv` is merged last; as a function it gets the backend's port.
 *
 * `peer`: a second install a scenario needs beside the backend under test (the federation host of
 * `remote-link`). It always runs Node, whatever `target` is, and leaves the labelled containers of the
 * running stack alone.
 */
export async function startStack(label: string, extraEnv: Record<string, string> | ((port: number) => Record<string, string>) = {}, peer = false): Promise<Stack> {
  // Node's `mcp` capability probe checks this file at boot; the baseline was recorded with it present, so without it
  // every recording's `capabilities` digest differs (docs/handoffs/c3815e7e.md). Fail here instead of as a false drift.
  if (!existsSync(join(NODE_REF, 'mcp-server', 'dist', 'index.js'))) {
    throw new Error('mcp-server/dist/index.js is missing: run `npm ci --ignore-scripts && npm run build` in mcp-server/ before recording');
  }
  const command = peer ? NODE_START : startCommand();
  const work = join(tmpdir(), stackWorkName(label, peer));
  rmSync(work, { recursive: true, force: true });
  for (const d of ['home', 'workspace', 'data', 'documents']) mkdirSync(join(work, d), { recursive: true });
  // A fixed set of executables, so neither agent CLIs installed for the user (claude, codex, …) nor any other
  // host program makes the recording depend on the workstation (executables.ts).
  const executables = pinExecutables(work, SYSTEM_PATH, process.execPath);
  writeFileSync(join(work, 'empty.env'), '');

  // A run killed before its cleanup (SIGKILL, crash in startup) leaves its labelled database behind.
  if (!peer) removeStrayContainers();
  const provider = await startFakeProvider(loadScript('default'));
  let db: Database | undefined;
  // The backend under test owns its database (STORAGE_MODE=embedded); peers always get a docker one.
  const ownDb = embedded && !peer;
  let backend: Backend | undefined;
  const cleanup = async () => {
    await backend?.stop();
    await provider.close();
    // A backend that died before `attachEmbedded` may still have left its server running.
    if (!db && ownDb && existsSync(join(work, 'data', 'postgres.json'))) db = attachEmbedded(join(work, 'data'));
    db?.stop();
    if (!process.env.CONFORMANCE_KEEP) rmSync(work, { recursive: true, force: true });
  };
  try {
    if (!ownDb) db = await startDatabase(`octipus-${label}-${peer ? 'peer' : target}-${process.pid}`);
    const port = await freePort();
    const env: Record<string, string> = {
      ...executables,
      LANG: 'C.UTF-8',
      TZ: 'UTC',
      HOME: join(work, 'home'),
      ENV_FILE: join(work, 'empty.env'),
      NODE_ENV: 'production',
      LOG_LEVEL: 'warn',
      // Embedded: a fixed port keeps the database URL (a replacement) the same across backend restarts.
      ...(db ? { STORAGE_MODE: 'external', DATABASE_URL: db.url } : { STORAGE_MODE: 'embedded', EMBEDDED_DB_PORT: String(await freePort()) }),
      API_HOST: '127.0.0.1',
      API_PORT: String(port),
      DATA_DIR: join(work, 'data'),
      WORKSPACE_PATH: join(work, 'workspace'),
      DOCUMENTS_PATH: join(work, 'documents'),
      MASTER_KEY: FIXED_SECRET('master'),
      JWT_SECRET: FIXED_SECRET('jwt'),
      SESSION_SECRET: FIXED_SECRET('session'),
      API_RATE_LIMIT_PER_MINUTE: '1000000',
      RATE_LIMIT_MAX: '1000000',
      // Every provider endpoint the backend might reach points at the fake.
      BOOTSTRAP_PROVIDER: 'custom-openai',
      BOOTSTRAP_MODEL: 'fake-model',
      BOOTSTRAP_API_KEY: 'conformance-fake-key',
      BOOTSTRAP_BASE_URL: `${provider.url}/v1`,
      OLLAMA_URL: provider.url,
      LITELLM_URL: `${provider.url}/v1`,
      LITELLM_PROXY_URL: `${provider.url}/v1`,
      // Web search answers from the fake provider; otherwise it falls back to a browser search of the live web.
      SEARXNG_URL: `${provider.url}/searxng`,
      // The Rust front's own /metrics token (scripts/start-rust-front.sh hands it to the front only), read by
      // `frontRouteKinds` at the end of a Rust run. Unknown to Node.
      FRONT_METRICS_TOKEN: FIXED_SECRET('front-metrics'),
      ...(CLOCK_SHIFT ? { CONFORMANCE_CLOCK_SHIFT_MS: CLOCK_SHIFT } : {}),
      ...(typeof extraEnv === 'function' ? extraEnv(port) : extraEnv),
    };
    mkdirSync(join(HERE, 'runs'), { recursive: true });
    const logPath = join(HERE, 'runs', `backend-${label === 'conformance' ? '' : `${label}-`}${peer ? 'peer' : target}.log`);
    backend = await startBackend(env, logPath, port, command);
    await pinScheduledBackup(env.HOME, undefined, peer ? 'node' : target);
    db ??= attachEmbedded(env.DATA_DIR);
    const stack: Stack = {
      work, provider, db, backend, port, cleanup,
      async restartBackend() {
        await stack.backend.stop();
        backend = await startBackend(env, logPath, port, command);
        stack.backend = backend;
      },
    };
    return stack;
  } catch (err) {
    await cleanup();
    throw err;
  }
}

/**
 * Node's static `ollama` capability probe (src/capabilities/service.ts) fetches this URL at boot with a 2 s timeout.
 * The baseline was recorded with the host's Ollama reachable; when it is not, the row reads `available: false`,
 * `reason: "fetch failed"` and every recording's `capabilities` digest differs (docs/handoffs/c3815e7e.md).
 * ponytail: checks reachability once per run; a probe slower than 2 s inside the backend can still flip the row.
 */
export async function requireOllama(url = 'http://localhost:11434/api/tags'): Promise<void> {
  let detail: string;
  try {
    const res = await fetch(url, { signal: AbortSignal.timeout(2000) });
    if (res.status < 500) return;
    detail = `HTTP ${res.status}`;
  } catch (err) {
    detail = (err as Error).message;
  }
  throw new Error(`Ollama at ${url} is unreachable (${detail}): the baseline's capabilities rows need it running before recording`);
}

export async function record(outDir: string): Promise<{ failedScenarios: string[] }> {
  await requireOllama();
  rmSync(outDir, { recursive: true, force: true });
  mkdirSync(outDir, { recursive: true });

  let stack: Stack | undefined;
  const onSignal = () => { void stack?.cleanup().finally(() => process.exit(130)); };
  process.once('SIGINT', onSignal);
  process.once('SIGTERM', onSignal);

  try {
    stack = await startStack('conformance');
    let { work, provider, db, backend, port } = stack;
    let replace = runReplacements({ work, ref: NODE_REF, repo: REPO, providerUrl: provider.url, backendOrigin: backend.origin, port, dbUrl: db.url });

    let previous = await settle(db, { replace }, provider, undefined, 6000);
    writeFileSync(join(outDir, '00-boot.json'), `${JSON.stringify({ scenario: 'boot', db: previous.tables }, null, 1)}\n`);

    process.env.API_URL = `${backend.origin}/api`;
    process.env.E2E_USERNAME = 'conformance_user';
    process.env.CONFORMANCE_DB_CONTAINER = db.container;
    process.env[PSQL_ENV] = JSON.stringify(db.psql);
    // Scenarios that need real directories (scan folders) make them here; recorded as `<work>`.
    process.env.CONFORMANCE_WORK = work;
    installRecorder(backend.origin);
    const { TestRunner } = await import('../node-reference/scripts/e2e/runner.ts');
    const { APIClient } = await import('../node-reference/scripts/e2e/client.ts');
    let client = new APIClient(process.env.API_URL);

    const only = process.env.CONFORMANCE_ONLY?.split(',').map((s) => s.trim());
    const failedScenarios: string[] = [];
    let afterConcurrent = false;
    const index: Array<{ name: string; tests: number; failed: number; unmatched: number }> = [];
    for (const [i, sc] of SCENARIOS.entries()) {
      if (only && !only.includes(sc.name)) continue;
      if (sc.freshStack && index.length > 0) {
        await stack.cleanup();
        stack = await startStack('conformance');
        ({ work, provider, db, backend, port } = stack);
        peerReplace.length = 0;
        replace = runReplacements({ work, ref: NODE_REF, repo: REPO, providerUrl: provider.url, backendOrigin: backend.origin, port, dbUrl: db.url });
        previous = await settle(db, { replace }, provider, undefined, 6000);
        afterConcurrent = false;
        process.env.API_URL = `${backend.origin}/api`;
        process.env.CONFORMANCE_DB_CONTAINER = db.container;
        process.env[PSQL_ENV] = JSON.stringify(db.psql);
        process.env.CONFORMANCE_WORK = work;
        installRecorder(backend.origin);
        client = new APIClient(process.env.API_URL);
      }
      process.stdout.write(`\n── ${sc.name}\n`);
      provider.load(loadScript(sc.script ?? 'default'));
      const rec = beginRecording();
      const runner = new TestRunner();
      let crash: string | null = null;
      try {
        for (const suite of await sc.load()) await suite(runner, client);
      } catch (err) {
        crash = (err as Error).message;
        process.stdout.write(`  scenario crashed: ${crash}\n`);
      }
      // Concurrent scenarios: sibling agents interleave their events in any order, so HTTP/WS ids are not numbered
      // (numbering follows first appearance), each WS stream is compared as a sorted multiset of frames and only the
      // RULES.unorderedArrays response arrays are sorted. DB ids stay numbered: normalizeTables orders them canonically.
      afterConcurrent ||= Boolean(sc.concurrent);
      const ctx: NormalizeContext = { ids: sc.concurrent ? undefined : new Map(), replace: [...peerReplace, ...replace], afterConcurrent };
      const debounced = provider.log.length > 0 || rec.http.some((p) => /^\/api\/skills|\/(notes|tasks)(\/|\?|$)/.test(p.path));
      const dbSnap = await settle(db, ctx, provider, previous, debounced ? 6000 : 1500);
      previous = dbSnap;
      endRecording();
      const result = {
        scenario: sc.name,
        crash,
        tests: runner.results.map((r) => ({ name: r.name, passed: r.passed, error: r.error ?? null })),
        http: rec.http.filter((p) => !RULES.dropStatuses.includes(p.status)),
        ws: rec.ws.map((s) => ({ path: s.path, frames: canonicalWsFrames(s.frames) })),
        // Only the mcp-tools scenario calls MCP tools; other recordings keep their shape.
        ...(rec.mcp.length ? { mcp: rec.mcp } : {}),
        // Sorted: concurrent children call the provider in either order; which calls happened is the contract, not their interleaving.
        provider: sortRows(provider.log.map((e) => ({ ...e }))),
        unmatched: provider.unmatched.map((u) => ({ path: u.path, lastUser: u.view.lastUser.slice(0, 200) })),
      };
      const file = `${String(i + 1).padStart(2, '0')}-${sc.name}.json`;
      const norm = normalize(result, ctx) as { ws: Array<{ frames: unknown[] }>; http: Array<{ method: string; path: string; response: unknown }> };
      if (sc.concurrent) norm.ws = norm.ws.map((s) => ({ ...s, frames: sortRows(s.frames) }));
      norm.http = sortUnorderedArrays(norm.http, Boolean(sc.concurrent));
      writeFileSync(join(outDir, file), `${JSON.stringify({ ...norm, db: dbSnap.tables }, null, 1)}\n`);
      const failed = result.tests.filter((t) => !t.passed).length;
      index.push({ name: sc.name, tests: result.tests.length, failed, unmatched: result.unmatched.length });
      if (failed || crash || result.unmatched.length) failedScenarios.push(sc.name);
    }
    writeFileSync(join(outDir, 'index.json'), `${JSON.stringify({ target, scenarios: index }, null, 1)}\n`);
    if (target === 'rust') await frontRouteKinds(backend.origin);
    return { failedScenarios };
  } finally {
    process.off('SIGINT', onSignal);
    process.off('SIGTERM', onSignal);
    await stack?.cleanup();
  }
}

/**
 * Evidence of what the Rust front served itself: its request counters by route kind (native / proxied / static),
 * printed and written to runs/front-route-kinds.txt. Not part of any recording, which must equal Node's.
 */
async function frontRouteKinds(origin: string): Promise<void> {
  const res = await unrecordedFetch(`${origin}/metrics?token=${FIXED_SECRET('front-metrics')}`);
  const lines = (await res.text()).split('\n').filter((l) => l.startsWith('http_requests_total'));
  const text = `${lines.join('\n')}\n`;
  writeFileSync(join(HERE, 'runs', 'front-route-kinds.txt'), text);
  process.stdout.write(`\nRust front requests by route kind (HTTP ${res.status}):\n${text}`);
}

async function main(): Promise<number> {
  const [mode, arg] = process.argv.slice(2);
  if (mode === 'record' || mode === 'baseline') {
    if (mode === 'baseline' && target !== 'node') throw new Error('the baseline is recorded from the Node backend (CONFORMANCE_TARGET=node)');
    const out = mode === 'baseline' ? join(HERE, 'baseline') : resolve(arg ?? join(HERE, 'runs', target));
    const { failedScenarios } = await record(out);
    console.log(`\nRecorded into ${out}`);
    // Failing suite assertions are part of the recorded behaviour, not a harness error; they are listed, not fatal.
    if (failedScenarios.length) console.log(`Scenarios with failing assertions or unmatched provider requests: ${failedScenarios.join(', ')}`);
    return 0;
  }
  if (mode === 'compare') {
    const runDir = arg ? resolve(arg) : join(HERE, 'runs', target);
    if (!arg) await record(runDir);
    const only = process.env.CONFORMANCE_ONLY?.split(',').map((s) => s.trim());
    if (only?.some((name) => !SCENARIOS.some((sc) => sc.name === name))) throw new Error('CONFORMANCE_ONLY contains an unknown scenario');
    const files = only ? SCENARIOS.flatMap((sc, i) => only.includes(sc.name) ? [`${String(i + 1).padStart(2, '0')}-${sc.name}.json`] : []) : undefined;
    const failed = compareDirs(join(HERE, 'baseline'), runDir, console.log, 40, files);
    console.log(failed ? `\n${failed} recording(s) differ from the baseline` : '\nNo differences from the baseline');
    return failed ? 1 : 0;
  }
  console.error('usage: run.ts record [outDir] | baseline | compare [runDir]');
  return 2;
}

if (import.meta.main) {
  main().then((code) => process.exit(code), (err) => {
    console.error((err as Error).stack ?? err);
    process.exit(1);
  });
}
