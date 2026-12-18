/**
 * Full-stack web E2E runner (plan docs/plans/rust-port-plan.md §6 layer 2).
 *
 *   BACKEND=node|rust tsx src/fullstack.ts [playwright args…]
 *
 * Starts the backend under test exactly as a conformance recording does (`startStack`: throwaway Postgres,
 * fake provider, fixed environment), registers a real user, then runs the
 * Playwright project `fullstack` from the repository root: the existing tests/web specs with every `/api/**`
 * stub and the `/gateway` socket stub disabled (tests/web/fixtures/auth.ts), minus the specs listed in
 * fullstack-excluded.json. Exits with Playwright's exit code; the stack is always torn down.
 *
 *   BACKEND=node tsx src/fullstack.ts --drift
 *
 * Instead of Playwright, compares the tests/web/fixtures/api-stubs.ts GET stubs with the backend's real answers
 * and writes stub-drift.md (src/stub-drift.ts).
 */
import { type ChildProcess, spawn } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const HERE = resolve(import.meta.dirname, '..');
const REPO = resolve(HERE, '..');
const backend = process.env.BACKEND ?? 'node';
if (backend !== 'node' && backend !== 'rust') throw new Error(`BACKEND must be node or rust, got ${backend}`);
// run.ts reads its target at module load.
process.env.CONFORMANCE_TARGET = backend;

export const FULLSTACK_USER = { username: 'fullstack_user', password: 'FullstackFixture123!' };

/** Register the fixture user (the first account on a fresh database) and return its bearer token and profile. */
export async function registerUser(origin: string): Promise<{ token: string; user: Record<string, unknown> }> {
  const res = await fetch(`${origin}/api/auth/register`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(FULLSTACK_USER),
  });
  const body = (await res.json().catch(() => ({}))) as { token?: string; error?: string };
  const token = body.token ?? res.headers.get('set-cookie')?.match(/session_token=([^;]+)/)?.[1];
  if (!res.ok || !token) throw new Error(`registration failed: ${res.status} ${body.error ?? ''}`);
  const me = await fetch(`${origin}/api/auth/me`, { headers: { Authorization: `Bearer ${token}` } });
  if (!me.ok) throw new Error(`/api/auth/me after registration: ${me.status}`);
  return { token, user: (await me.json()) as Record<string, unknown> };
}

/** Exit code of `child`; a spawn failure (e.g. ENOENT) is reported and counts as 1, so the caller still cleans up. */
export function exitCode(child: ChildProcess): Promise<number> {
  return new Promise<number>((r) => {
    child.once('error', (err) => {
      console.error(`playwright: ${err.message}`);
      r(1);
    });
    child.once('exit', (code, signal) => r(code ?? (signal ? 1 : 0)));
  });
}

async function main(): Promise<number> {
  const { startStack } = await import('./run.ts');
  const stack = await startStack('fullstack');
  let child: ChildProcess | undefined;
  // Playwright and its web server must not outlive the backend they test.
  const stop = () => {
    child?.kill('SIGTERM');
    void stack.cleanup().finally(() => process.exit(130));
  };
  process.once('SIGINT', stop);
  process.once('SIGTERM', stop);
  try {
    const { token, user } = await registerUser(stack.backend.origin);
    if (process.argv[2] === '--drift') {
      const { checkStubs, renderReport } = await import('./stub-drift.ts');
      // By URL, so tsc does not type-check the web fixtures under this package's settings.
      const stubs = (await import(pathToFileURL(resolve(REPO, 'tests/web/fixtures/api-stubs.ts')).href)) as Record<string, unknown>;
      const contract = JSON.parse(readFileSync(resolve(REPO, 'contract/openapi.json'), 'utf8')) as { paths: Record<string, object> };
      const checks = await checkStubs(stack.backend.origin, token, stubs, contract.paths);
      writeFileSync(resolve(HERE, 'stub-drift.md'), renderReport(checks, backend === 'node' ? 'Node' : 'Rust front'));
      console.log(`stub-drift.md: ${checks.filter((c) => c.verdict === 'drift').length} drifted of ${checks.length}`);
      return 0;
    }
    // Screens such as Eval need a configured model before their picker renders.
    const model = await fetch(`${stack.backend.origin}/api/models`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({
        name: 'fullstack-fixture',
        provider: 'custom-openai',
        modelId: 'fake-model',
        endpoint: `${stack.provider.url}/v1`,
      }),
    });
    if (!model.ok) throw new Error(`full-stack model setup failed: ${model.status} ${await model.text()}`);
    child = spawn(resolve(REPO, 'node_modules/.bin/playwright'), ['test', ...process.argv.slice(2)], {
      cwd: REPO,
      stdio: 'inherit',
      env: {
        ...process.env,
        E2E_FULLSTACK_API_PORT: String(stack.port),
        E2E_FULLSTACK_TOKEN: token,
        E2E_FULLSTACK_USER: JSON.stringify(user),
      },
    });
    return await exitCode(child);
  } finally {
    process.off('SIGINT', stop);
    process.off('SIGTERM', stop);
    await stack.cleanup();
  }
}

if (import.meta.main) {
  main().then((code) => process.exit(code), (err) => {
    console.error((err as Error).stack ?? err);
    process.exit(1);
  });
}
