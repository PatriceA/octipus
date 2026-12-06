/** Structural diff of two normalised recordings. */
import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

export interface Difference { path: string; expected: unknown; actual: unknown }

const short = (v: unknown) => {
  const s = JSON.stringify(v);
  return s === undefined ? 'undefined' : s.length > 160 ? `${s.slice(0, 157)}...` : s;
};

export function diff(expected: unknown, actual: unknown, path = '$', out: Difference[] = []): Difference[] {
  if (expected === actual) return out;
  if (Array.isArray(expected) && Array.isArray(actual)) {
    for (let i = 0; i < Math.max(expected.length, actual.length); i++) diff(expected[i], actual[i], `${path}[${i}]`, out);
    return out;
  }
  if (expected && actual && typeof expected === 'object' && typeof actual === 'object' && !Array.isArray(expected) && !Array.isArray(actual)) {
    const e = expected as Record<string, unknown>;
    const a = actual as Record<string, unknown>;
    for (const k of new Set([...Object.keys(e), ...Object.keys(a)])) diff(e[k], a[k], `${path}.${k}`, out);
    return out;
  }
  out.push({ path, expected, actual });
  return out;
}

/** Compare all recordings, or an explicit scenario selection; missing selected files still fail. */
export function compareDirs(baselineDir: string, runDir: string, log = console.log, maxPerFile = 40, onlyFiles?: readonly string[]): number {
  if (!existsSync(baselineDir)) throw new Error(`no baseline at ${baselineDir} — record one with \`npm run baseline\``);
  const recordings = (dir: string) => readdirSync(dir).filter((f) => f.endsWith('.json') && f !== 'index.json');
  const runFiles = recordings(runDir);
  if (!runFiles.length) throw new Error(`no recordings in ${runDir}`);
  if (onlyFiles && (!onlyFiles.length || onlyFiles.some((f) => !/^[0-9]+-[a-z0-9-]+\.json$/.test(f)))) throw new Error('invalid scenario recording selection');
  const files = onlyFiles ? [...new Set(onlyFiles)].sort() : [...new Set([...recordings(baselineDir), ...runFiles])].sort();
  let failed = 0;
  for (const f of files) {
    const base = join(baselineDir, f);
    if (!existsSync(join(runDir, f))) {
      log(`✗ ${f}: missing from run`);
      failed++;
      continue;
    }
    if (!existsSync(base)) {
      log(`✗ ${f}: not in baseline`);
      failed++;
      continue;
    }
    const d = diff(JSON.parse(readFileSync(base, 'utf8')), JSON.parse(readFileSync(join(runDir, f), 'utf8')));
    if (!d.length) {
      log(`✓ ${f}`);
      continue;
    }
    failed++;
    log(`✗ ${f}: ${d.length} difference(s)`);
    for (const x of d.slice(0, maxPerFile)) log(`    ${x.path}\n      baseline: ${short(x.expected)}\n      run:      ${short(x.actual)}`);
    if (d.length > maxPerFile) log(`    … ${d.length - maxPerFile} more`);
  }
  return failed;
}
