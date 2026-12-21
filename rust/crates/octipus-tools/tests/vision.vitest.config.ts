/**
 * Runs tests/vision-peer.test.ts (the Node side of tests/vision_parity.rs)
 * from the repository root. Deleted with src/ in phase 6.
 */
import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vitest/config';

const root = fileURLToPath(new URL('../../../..', import.meta.url));

export default defineConfig({
  root,
  resolve: { tsconfigPaths: true },
  test: {
    include: ['rust/crates/octipus-tools/tests/vision-peer.test.ts'],
    pool: 'forks',
    testTimeout: 300_000,
  },
});
