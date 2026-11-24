import { readFileSync } from 'node:fs';
import { defineConfig, devices } from '@playwright/test';

/**
 * Playwright config for the web E2E suite (`tests/web`).
 *
 * The specs drive the web app (web/) with every `/api/**` call stubbed at the
 * browser (see tests/web/fixtures/), so no backend, database, or provider keys
 * are needed — just the front-end. `webServer` builds and serves a PRODUCTION
 * bundle on :3017 and Playwright waits for it before the run. See the
 * `webServer` block below for why production, not dev.
 *
 * The unit runner excludes tests/web (see vitest.config.ts); this config is the
 * only thing that runs these specs.
 */
// Tests own their server and output directory: never rebuild the live UI.
const PORT = Number(process.env.WEB_PORT || 3017);
const BASE_URL = `http://localhost:${PORT}`;

/**
 * Full-stack mode (plan docs/plans/rust-port-plan.md §6 layer 2): set by
 * `conformance/src/fullstack.ts`, which starts a real backend (Node, or the
 * Rust front over Node) with the conformance fake provider and a fresh
 * database. Only the `fullstack` project exists then: the same specs, no
 * `/api/**` stubs (tests/web/fixtures/auth.ts), minus the specs listed with
 * their reason in conformance/fullstack-excluded.json.
 */
const FULLSTACK_API_PORT = process.env.E2E_FULLSTACK_API_PORT;
const FULLSTACK_PORT = Number(process.env.E2E_FULLSTACK_WEB_PORT || 3018);
interface FullstackExcluded { specs: Record<string, string>; tests: Record<string, Record<string, string>> }
const fullstackExcluded = (): FullstackExcluded =>
  JSON.parse(readFileSync('conformance/fullstack-excluded.json', 'utf8')) as FullstackExcluded;
const escapeRe = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
/** Playwright greps "<project> <file> <describe…> <title> <tags>"; one alternative per excluded test. */
const excludedTests = (ex: FullstackExcluded) => new RegExp(Object.entries(ex.tests)
  .flatMap(([file, titles]) => Object.keys(titles).map((t) => `(?:^|[ /])${escapeRe(file)} ${escapeRe(t)}(?: @\\S+)*$`))
  .join('|') || '$^');

export default defineConfig({
  testDir: './tests/web',
  // Fail the build if a spec is left `.only` in CI.
  forbidOnly: !!process.env.CI,
  fullyParallel: true,
  retries: process.env.CI ? 1 : 0,
  workers: process.env.CI ? 2 : undefined,
  reporter: process.env.CI
    ? [['github'], ['html', { open: 'never' }], ['list']]
    : [['list']],
  timeout: 30_000,
  expect: { timeout: 10_000 },
  use: {
    baseURL: BASE_URL,
    trace: 'on-first-retry',
    screenshot: 'only-on-failure',
  },
  projects: FULLSTACK_API_PORT
    ? [{
      name: 'fullstack',
      testIgnore: Object.keys(fullstackExcluded().specs).map((spec) => `**/tests/web/${spec}`),
      grepInvert: excludedTests(fullstackExcluded()),
      // 127.0.0.1, not localhost: the backend listens on IPv4 loopback and the
      // bundle opens its WebSockets to this hostname on the backend port.
      use: { ...devices['Desktop Chrome'], baseURL: `http://127.0.0.1:${FULLSTACK_PORT}` },
    }]
    : [{ name: 'chromium', use: { ...devices['Desktop Chrome'] } }],
  webServer: FULLSTACK_API_PORT ? {
    // The bundle bakes the backend port in for its WebSockets, so it is built
    // per run; serve.mjs proxies /api, /a and /__artifacts__ to the backend.
    command: 'npm run build && npm run start',
    env: {
      WEB_PORT: String(FULLSTACK_PORT),
      OCTIPUS_WEB_DIST_DIR: 'dist-test-fullstack',
      NEXT_PUBLIC_API_PORT: FULLSTACK_API_PORT,
      INTERNAL_API_URL: `http://127.0.0.1:${FULLSTACK_API_PORT}`,
    },
    cwd: 'web',
    url: `http://127.0.0.1:${FULLSTACK_PORT}`,
    reuseExistingServer: false,
    timeout: 300_000,
    stdout: 'pipe',
    stderr: 'pipe',
  } : {
    // Build a separate production bundle, including in CI, so tests cannot
    // remove chunks referenced by tabs connected to the live server.
    command: 'npm run build && npm run start',
    env: { WEB_PORT: String(PORT), OCTIPUS_WEB_DIST_DIR: 'dist-test' },
    cwd: 'web',
    url: BASE_URL,
    reuseExistingServer: false,
    timeout: 300_000,
    stdout: 'pipe',
    stderr: 'pipe',
  },
});
