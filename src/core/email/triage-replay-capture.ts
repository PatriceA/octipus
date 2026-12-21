/**
 * Explicit, single-batch private capture for a paired decision-model replay.
 * No mail content enters the ordinary shadow log. Disabled unless the owner
 * arms control.json; the atomic claim prevents two mailbox batches consuming it.
 */
import { chmod, mkdir, open, readFile, rename, writeFile } from 'node:fs/promises';
import { homedir } from 'node:os';
import { join } from 'node:path';
import { createHash } from 'node:crypto';

export const replayRoot = () => join(homedir(), '.octipus', 'triage-replay');
export interface ReplayCapture {
  record(entry: Record<string, unknown>): Promise<void>;
  finish(status: 'complete' | 'failed'): Promise<void>;
}
export async function beginTriageReplay(
  userId: string, runId: string, metadata: Record<string, unknown>, root = replayRoot(),
): Promise<ReplayCapture | null> {
  // Existing suites and isolated app instances must never consume a live arm.
  if (process.env.NODE_ENV === 'test' && root === replayRoot()) return null;
  let control: { userId: string; captureId: string; expiresAt: string };
  try { control = JSON.parse(await readFile(join(root, 'control.json'), 'utf8')); }
  catch (err) { if ((err as NodeJS.ErrnoException).code === 'ENOENT') return null; throw err; }
  if (control.userId !== userId || Date.parse(control.expiresAt) <= Date.now()) return null;
  if (!Number.isFinite(Date.parse(control.expiresAt)) || !/^[a-f0-9-]{36}$/.test(control.captureId)) {
    throw new Error('Invalid triage replay control; re-arm capture.');
  }
  try { await rename(join(root, 'control.json'), join(root, `claimed-${control.captureId}.json`)); }
  catch (err) { if ((err as NodeJS.ErrnoException).code === 'ENOENT') return null; throw err; }
  await mkdir(root, { recursive: true, mode: 0o700 });
  await chmod(root, 0o700);
  const file = await open(join(root, `${control.captureId}.jsonl`), 'wx', 0o600);
  let pending = Promise.resolve();
  let failed = false;
  const capture: ReplayCapture = {
    record(entry) {
      // Serialize NOW: a caller cannot mutate inputs while a disk write waits.
      const line = JSON.stringify({ ...entry, runId, at: new Date().toISOString() }) + '\n';
      pending = pending.then(async () => { await file.writeFile(line); }).catch(() => { failed = true; });
      return pending;
    },
    async finish(status) {
      try {
        await capture.record({ event: 'capture_finished', status: failed ? 'failed' : status });
        await file.sync();
      } catch { failed = true; }
      finally { await file.close().catch(() => { failed = true; }); }
      await writeFile(join(root, `${control.captureId}.status.json`), JSON.stringify({
        terminal: true, state: failed ? 'failed' : status, captureId: control.captureId, runId,
        file: `${control.captureId}.jsonl`,
      }), { mode: 0o600 });
      if (failed) throw new Error('Triage replay capture write failed; do not use this dataset.');
    },
  };
  await capture.record({ event: 'capture_started', schemaVersion: 1, captureId: control.captureId, userId, ...metadata });
  return capture;
}

export function replayInput(messageId: string, state: unknown, questions: unknown): Record<string, unknown> {
  const request = structuredClone({ state, questions });
  return { event: 'input', messageId, request,
    requestSha256: createHash('sha256').update(JSON.stringify(request)).digest('hex') };
}
