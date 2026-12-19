/**
 * Pins the length of the temporary root every stack's work dir lives under (`startStack`, skills-scenario's
 * BACKEND_HOME). Import it before any module that reads `tmpdir()`.
 *
 * `<work>` masks the path itself, but not its length: the root prompt's "Workspace folders" section names the
 * absolute workspace root twice (frozen reference src/core/agent/root-runner.ts), and its `chars`/`tokens` land in
 * every message's `metadata.promptComposition`. The baseline was recorded under a 45-character TMPDIR. A caller with
 * another TMPDIR (rust/scripts/gate-run.sh hands out `/tmp/ogr.XXXXXX`, 15 characters) shifted those counts by 60
 * characters and failed every recording from 18-chat on, without any change in behaviour.
 */
import { mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

export const RECORDED_TMPDIR_LENGTH = 45;

const parent = tmpdir().length + '/oconf-XXXXXX/'.length < RECORDED_TMPDIR_LENGTH ? tmpdir() : '/tmp';
const base = mkdtempSync(join(parent, 'oconf-'));
export const WORK_ROOT = join(base, 'w'.repeat(RECORDED_TMPDIR_LENGTH - base.length - 1));
mkdirSync(WORK_ROOT);
if (WORK_ROOT.length !== RECORDED_TMPDIR_LENGTH) throw new Error(`work root ${WORK_ROOT} is not ${RECORDED_TMPDIR_LENGTH} characters long`);
process.env.TMPDIR = WORK_ROOT;
process.on('exit', () => rmSync(base, { recursive: true, force: true }));

/**
 * The name of a stack's work dir under WORK_ROOT (`startStack`): its path is masked as `<work>` but its length reaches
 * the prompt counts, so it never carries the free-form CONFORMANCE_TARGET (`main` is as long as the baseline's `node`).
 */
export const stackWorkName = (label: string, peer = false): string => `octipus-${label}-${peer ? 'peer' : 'main'}`;
