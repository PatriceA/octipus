import { describe, expect, test } from 'vitest';
import { mkdtemp, readFile, stat, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { randomUUID } from 'node:crypto';
import { beginTriageReplay, replayInput } from './triage-replay-capture';

async function armed(expiry = Date.now() + 60000) {
  const root = await mkdtemp(join(tmpdir(), 'triage-replay-test-'));
  const captureId = randomUUID();
  await writeFile(join(root, 'control.json'), JSON.stringify({ userId: 'owner', captureId, expiresAt: new Date(expiry).toISOString() }), { mode: 0o600 });
  return { root, captureId };
}
describe('one-shot private triage replay capture', () => {
  test('another user cannot consume the arm; concurrent owner batches claim it once', async () => {
    const { root, captureId } = await armed();
    expect(await beginTriageReplay('other', 'run-other', {}, root)).toBeNull();
    const results = await Promise.all(['one', 'two'].map(id => beginTriageReplay('owner', id, {}, root)));
    expect(results.filter(Boolean)).toHaveLength(1);
    await results.find(Boolean)!.finish('complete');
    expect((await stat(join(root, captureId + '.jsonl'))).mode & 0o777).toBe(0o600);
    expect((await stat(root)).mode & 0o777).toBe(0o700);
  });
  test('expired arms do not record mail', async () => {
    const { root } = await armed(Date.now() - 1000);
    expect(await beginTriageReplay('owner', 'r', {}, root)).toBeNull();
  });
  test('snapshots preserve exact worked examples and question order before inference', async () => {
    const { root, captureId } = await armed();
    const capture = await beginTriageReplay('owner', 'r', { thresholds: { priority: .7, category: .7 } }, root);
    const state = { mail: { subject: 'private-test' }, examples: [{ labelledBy: 'owner', priority: 'normal' }] };
    const questions = { action: { type: 'noul', criteria: { true: 'yes', false: 'no' } }, category: { type: 'choice', criteria: { work: 'Work', other: 'Other' } } };
    const input = replayInput('m1', state, questions);
    const expected = structuredClone(input);
    const write = capture!.record(input);
    state.examples[0].priority = 'high';
    (input.request as { state: typeof state }).state.mail.subject = 'mutated';
    await write; await capture!.finish('complete');
    const records = (await readFile(join(root, captureId + '.jsonl'), 'utf8')).trim().split('\n').map(line => JSON.parse(line));
    expect(records[1].request).toEqual(expected.request);
    expect(records[1].requestSha256).toBe(expected.requestSha256);
    expect(records.at(-1)).toMatchObject({ event: 'capture_finished', status: 'complete' });
  });
  test('a failed run is explicitly incomplete rather than a usable dataset', async () => {
    const { root, captureId } = await armed();
    const capture = await beginTriageReplay('owner', 'r', {}, root);
    await capture!.finish('failed');
    const lines = (await readFile(join(root, captureId + '.jsonl'), 'utf8')).trim().split('\n');
    expect(JSON.parse(lines.at(-1)!)).toMatchObject({ event: 'capture_finished', status: 'failed' });
    expect(JSON.parse(await readFile(join(root, captureId + '.status.json'), 'utf8'))).toMatchObject({ terminal: true, state: 'failed' });
  });
});
