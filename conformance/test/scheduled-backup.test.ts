import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, it } from 'node:test';
import { scheduledSlot } from '../node-reference/src/core/backup/service.ts';
import { pinScheduledBackup } from '../src/run.ts';

// A run crossing backup.hour:00 must not start a second scheduled backup (docs/handoffs/9ea112cc.md).
describe('pinScheduledBackup', () => {
  it('covers the next daily slot even when the boot marker is stale', async (t) => {
    const home = mkdtempSync(join(tmpdir(), 'conf-slot-'));
    try {
      const root = join(home, '.octipus', 'backups');
      mkdirSync(root, { recursive: true });
      const boot = new Date(2026, 11, 16, 1, 59, 59, 999);
      const boundary = new Date(2026, 11, 16, 2);
      const marker = join(root, 'last-scheduled.json');
      const status = join(root, 'last-run.json');
      const original = JSON.stringify({ at: boot.toISOString(), reason: 'scheduled', ok: true });
      writeFileSync(status, original);
      writeFileSync(marker, JSON.stringify({ at: boot.toISOString() }));
      const covered = (now: Date) => Date.parse(JSON.parse(readFileSync(marker, 'utf8')).at) >= scheduledSlot(now, 2).getTime();
      assert.equal(covered(boot), true);
      assert.equal(covered(boundary), false);
      const start = performance.now();
      for (let i = 0; i < 100; i++) {
        await pinScheduledBackup(home, 0);
        assert.equal(covered(boundary), true);
      }
      t.diagnostic(`100 ready backup pins and slot checks: ${(performance.now() - start).toFixed(2)} ms`);
      assert.equal(covered(new Date(2026, 11, 17, 2)), true);
      assert.equal(readFileSync(status, 'utf8'), original);
    } finally { rmSync(home, { recursive: true, force: true }); }
  });

  it('leaves a malformed marker untouched when the boot status is missing', async () => {
    const home = mkdtempSync(join(tmpdir(), 'conf-no-status-'));
    try {
      const root = join(home, '.octipus', 'backups');
      mkdirSync(root, { recursive: true });
      const marker = join(root, 'last-scheduled.json');
      writeFileSync(marker, '{');
      await assert.rejects(pinScheduledBackup(home, 0), /wrote no .*last-run\.json/);
      assert.equal(readFileSync(marker, 'utf8'), '{');
    } finally { rmSync(home, { recursive: true, force: true }); }
  });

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

  it('leaves a custom target without Node backup status alone', async () => {
    const home = mkdtempSync(join(tmpdir(), 'conf-custom-'));
    try {
      await pinScheduledBackup(home, 0, 'custom');
      assert.equal(existsSync(join(home, '.octipus')), false);
    } finally { rmSync(home, { recursive: true, force: true }); }
  });

  it('fails loudly when the boot run never happens', async () => {
    const home = mkdtempSync(join(tmpdir(), 'conf-backup-'));
    try {
      await assert.rejects(pinScheduledBackup(home, 300), /wrote no .*last-run\.json/);
    } finally { rmSync(home, { recursive: true, force: true }); }
  });
});
