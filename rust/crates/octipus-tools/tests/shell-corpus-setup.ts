/**
 * Records the shell test corpus for tests/shell_parity.rs.
 *
 * Passed to vitest as an extra setup file while Node's own shell suites run
 * (src/tools/shell/*.test.ts). It wraps the content-policy exports so every
 * input those suites hand them is appended to SHELL_CORPUS_OUT as one JSON
 * line `{ fn, args }`. tests/shell-peer.ts then answers each input with
 * Node's functions; that is the recorded fixture.
 *
 * Deleted with src/ in phase 6 (the parity it records ends there).
 */
import { appendFileSync } from 'node:fs';
import { vi } from 'vitest';

const out = process.env.SHELL_CORPUS_OUT;
const record = (fn: string, args: unknown[]) => {
  if (out) appendFileSync(out, `${JSON.stringify({ fn, args })}\n`);
};

function wrap<T extends Record<string, unknown>>(module: T, names: string[]): T {
  const copy: Record<string, unknown> = { ...module };
  for (const name of names) {
    const original = module[name] as (...args: unknown[]) => unknown;
    // Only the arguments that are data: the policy passes a callback as the
    // second argument of shellCommandSegments, which is not recordable.
    copy[name] = (...args: unknown[]) => {
      record(name, args.filter(a => typeof a !== 'function'));
      return original(...args);
    };
  }
  return copy as T;
}

vi.mock('../../../../src/tools/shell/policy', async (importOriginal) =>
  wrap(await importOriginal(), ['tokenizeSafe', 'commandPolicyViolation', 'matchElevatedCommand', 'matchDestructiveCommand']));
vi.mock('../../../../src/tools/shell/command-positions', async (importOriginal) =>
  wrap(await importOriginal(), ['shellCommandSegments']));
vi.mock('../../../../src/tools/shell/owned-temp-cleanup', async (importOriginal) =>
  wrap(await importOriginal(), ['withoutOwnedTempCleanup']));
vi.mock('../../../../src/tools/shell/exit-code-semantics', async (importOriginal) =>
  wrap(await importOriginal(), ['interpretExit']));
