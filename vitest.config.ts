import { globSync } from 'node:fs';
import { defineConfig } from 'vitest/config';

/**
 * Shared settings. The two projects below differ only in how much of the suite
 * may run at once.
 */
const common = {
  setupFiles: ['./src/test-setup.ts'],
  testTimeout: 30_000,
  hookTimeout: 30_000,
  teardownTimeout: 10_000,
  // One process per test file. The previous runner shared a process, which is
  // how a module mock in one suite leaked into another and produced tests that
  // passed alone and failed in CI. Isolation is the fix for that class.
  pool: 'forks' as const,
};

// `.spec.ts` as well as `.test.ts`: the tree carries both, and matching only
// one silently skips a real suite.
const ALL = [
  'src/**/*.test.ts',
  'scripts/**/*.test.ts',
  // `bin/` was never scanned, so bin/octi.test.ts sat dead for the whole Node
  // migration — still importing `bun:test`, never run, and covering the CLI
  // that every install goes through.
  'bin/**/*.test.ts',
  // The first-party plugins' tests sit beside their packages (plugins/<name>.test.ts),
  // never inside one: a package directory is what gets hashed and installed.
  'plugins/*.test.ts',
  'src/**/*.spec.ts',
  'scripts/**/*.spec.ts',
];
const NEVER = ['node_modules/**', 'dist/**', 'tests/web/**', 'web/**'];

// `globSync` returns platform separators, and these paths go back out as glob
// patterns — where a backslash is an escape, not a separator. On Windows every
// project's `include` then matched nothing and `vitest run <file>` reported
// "No test files found". Posix separators work on both platforms.
const testFiles = ALL.flatMap((pattern) => globSync(pattern))
  .map((file) => file.replaceAll('\\', '/'))
  .sort();

export default defineConfig({
  resolve: { tsconfigPaths: true },
  test: {
    // Own one exclusive root per invocation, shared with workers via provide.
    // Files clean their own fixtures after teardown; the run root is removed
    // after all projects finish.
    globalSetup: ['./src/test-helpers/tmp-cleanup.ts'],
    coverage: {
      provider: 'v8',
      reporter: ['lcov'],
      reportsDirectory: 'coverage',
      exclude: ['**/octipus-ext-*/**', '**/*.test.ts', 'node_modules/**'],
    },
    // Since Vitest 5 an inline project inherits the config that declares it,
    // so the resolver above already applies here.
    projects: [
      { test: { ...common, name: 'terminal', include: ['tests/tui/*.e2e.test.ts'], maxWorkers: 1, fileParallelism: false } },
      { test: { ...common, name: 'unit', include: testFiles, exclude: NEVER } },
    ],
  },
});
