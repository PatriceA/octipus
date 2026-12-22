/**
 * Runs Node's shell suites with the corpus recorder (shell-corpus-setup.ts):
 *
 *   SHELL_CORPUS_OUT=<file> npx vitest run -c rust/crates/octipus-tools/tests/shell-corpus.vitest.config.ts
 *
 * from the repository root. tests/shell_parity.rs does this when
 * RECORD_SHELL_FIXTURE=1. Deleted with src/ in phase 6.
 */
import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vitest/config';

const root = fileURLToPath(new URL('../../../..', import.meta.url));

export default defineConfig({
  root,
  resolve: { tsconfigPaths: true },
  test: {
    globalSetup: ['./src/test-helpers/tmp-cleanup.ts'],
    setupFiles: ['./rust/crates/octipus-tools/tests/shell-corpus-setup.ts', './src/test-setup.ts'],
    include: ['src/tools/shell/*.test.ts'],
    pool: 'forks',
    testTimeout: 30_000,
  },
});
