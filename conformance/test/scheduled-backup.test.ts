import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, it } from 'node:test';
import { pinScheduledBackup } from '../src/run.ts';

// A run crossing backup.hour:00 must not start a second scheduled backup (docs/handoffs/9ea112cc.md).
describe('pinScheduledBackup', () => {
  it('waits for the boot run, then marks every later slot as done and keeps last-run.json', async () => {
    const home = mkdtempSync(join(tmpdir(), 'conf-backup-'));
    try {
      const root = join(home, '.octipus', 'backups');
      const lastRun = '{"ok":false,"reason":"scheduled"}';
      setTimeout(() => {
        mkdirSync(root, { recursive: true });
        writeFileSync(join(root, 'last-scheduled.json'), '{"at":"2026-12-16T01:59:40.000Z"}');
        writeFileSync(join(root, 'last-run.json'), lastRun);
      }, 300);
      await pinScheduledBackup(home);
      const marker = JSON.parse(readFileSync(join(root, 'last-scheduled.json'), 'utf8')) as { at: string };
      // Node's check: `Date.parse(last.at) >= slot` skips the slot.
      assert.ok(Date.parse(marker.at) > Date.parse('9000-01-01T02:00:00Z'));
      assert.equal(readFileSync(join(root, 'last-run.json'), 'utf8'), lastRun);
    } finally { rmSync(home, { recursive: true, force: true }); }
  });

  it('fails loudly when the boot run never happens', async () => {
    const home = mkdtempSync(join(tmpdir(), 'conf-backup-'));
    try {
      await assert.rejects(pinScheduledBackup(home, 300), /wrote no .*last-run\.json/);
    } finally { rmSync(home, { recursive: true, force: true }); }
  });
});
