import assert from 'node:assert/strict';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { it } from 'node:test';
import { diffBaselines, rustBasisCheck } from '../src/decisions.ts';

it('decision reports must equal their committed baseline byte for byte', () => {
  const dir = mkdtempSync(join(tmpdir(), 'decisions-'));
  const report = { set: 'a', fingerprint: 'f', summary: {} as never, outcomes: [{ id: 'x', group: 'base' as const, expected: 'allow' as const, actual: 'allow' as const, correct: true }] };
  writeFileSync(join(dir, 'a.baseline.json'), `${JSON.stringify(report, null, 2)}\n`);
  assert.deepEqual(diffBaselines([report], dir), []);
  assert.deepEqual(diffBaselines([{ ...report, outcomes: [{ ...report.outcomes[0], actual: 'refuse', correct: false }] }], dir), ['a']);
  assert.deepEqual(diffBaselines([{ ...report, set: 'missing' }], dir), ['a', 'missing']);
});

it('a native helper verdict is only allow or refuse-with-reason; anything else is an error', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'decisions-helper-'));
  const helper = (name: string, body: string) => {
    const path = join(dir, name);
    writeFileSync(path, `#!/bin/sh\ncat >/dev/null\n${body}\n`, { mode: 0o755 });
    return path;
  };
  const decide = (exe: string, timeoutMs?: number) =>
    rustBasisCheck(exe, 'postgres://unused', timeoutMs)({}, { sessionId: 's', userId: 'u', trigger: 'user' as never }, null, { thisTurn: true });
  assert.deepEqual(await decide(helper('allow', `echo '{"actual":"allow"}'`)), {});
  assert.deepEqual(await decide(helper('refuse', `echo '{"actual":"refuse","reason":"no basis"}'`)), { refused: 'no basis' });
  // Exit 0 with malformed output used to be graded as a refusal with reason ''.
  for (const [name, body] of [['empty', 'true'], ['object', `echo '{}'`], ['noreason', `echo '{"actual":"refuse"}'`], ['other', `echo '{"actual":"maybe"}'`], ['text', 'echo ok']]) {
    await assert.rejects(decide(helper(name, body)), /companion_basis .*(no JSON verdict|invalid verdict)/, name);
  }
  await assert.rejects(decide(helper('crash', 'echo boom >&2; exit 3')), /exited 3 .*boom/);
  await assert.rejects(decide(helper('hang', 'sleep 5'), 200), /failed after 200 ms limit/);
});
