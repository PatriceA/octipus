import { defineConfig, devices } from '@playwright/test';

/**
 * The web app on the real backend (`tests/web-live`), started by
 * rust/scripts/web-live.sh. Unlike the suite in tests/web nothing is stubbed: the
 * server under test serves both the app and its API.
 *
 * One worker, in order: the first spec sets up the empty install the others use,
 * so without it they do not run.
 */
export default defineConfig({
  testDir: '.',
  outputDir: '../../test-results/live',
  forbidOnly: !!process.env.CI,
  fullyParallel: false,
  workers: 1,
  // A test that needs a second try hides the kind of bug this suite is for.
  retries: 0,
  reporter: process.env.CI ? [['github'], ['list']] : [['list']],
  timeout: 60_000,
  expect: { timeout: 15_000 },
  use: {
    ...devices['Desktop Chrome'],
    baseURL: process.env.OCTIPUS_LIVE_URL,
    screenshot: 'only-on-failure',
    actionTimeout: 15_000,
  },
  projects: [
    { name: 'first start', testMatch: '01-first-start.spec.ts' },
    { name: 'live', testIgnore: '01-first-start.spec.ts', dependencies: ['first start'] },
  ],
});
