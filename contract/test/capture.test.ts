import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { CONTRACT_DIR, REPO_ROOT, sortKeys, stableJson } from '../scripts/lib';

describe('stable contract JSON', () => {
  it('sorts nested keys without changing array order or input', () => {
    const input = { z: [{ b: 2, a: 1 }, null, false, 0, ''], a: { z: 2, a: 1 } };
    const before = JSON.stringify(input);
    expect(stableJson(input)).toBe(stableJson({ a: { a: 1, z: 2 }, z: input.z }));
    expect(Object.keys((sortKeys(input) as typeof input).z[0] as object)).toEqual(['a', 'b']);
    expect(JSON.stringify(input)).toBe(before);
    expect(JSON.parse(stableJson(input)).z).toEqual(input.z);
  });

  it('preserves prototype-like JSON keys', () => {
    const input = JSON.parse('{"__proto__":{"safe":true},"constructor":"data","toString":null}');
    expect(JSON.parse(stableJson(input))).toEqual(input);
    expect(Object.hasOwn(sortKeys(input) as object, '__proto__')).toBe(true);
  });

  it('omits undefined object fields and emits null for undefined array entries', () => {
    expect(stableJson({ z: undefined, a: [undefined, null] })).toBe('{\n  "a": [\n    null,\n    null\n  ]\n}\n');
  });

  it.each([null, false, 0, '', [], {}])('serializes boundary value %j with a trailing newline', (value) => {
    expect(JSON.parse(stableJson(value))).toEqual(value);
    expect(stableJson(value).endsWith('\n')).toBe(true);
  });

  it('uses code-unit ordering for nonnumeric keys', () => {
    expect(Object.keys(sortKeys({ é: 1, z: 2, Z: 3, a: 4 }) as object)).toEqual(['Z', 'a', 'z', 'é']);
  });
});

describe('capture CLI rejection', () => {
  it.each(['unknown', '', 'toString', 'constructor', '__proto__'])('rejects invalid step %j before spawning a generator', (step) => {
    const run = spawnSync(process.execPath, ['--import', 'tsx', join(CONTRACT_DIR, 'scripts/capture.ts'), step], {
      cwd: REPO_ROOT,
      encoding: 'utf8',
      timeout: 10_000,
    });
    expect(run.error).toBeUndefined();
    expect(run.status).toBe(1);
    expect(run.stderr).toContain(`Unknown step "${step}"; steps: openapi, ws, mcp, db, fixtures`);
    expect(run.stdout).toBe('');
  });
});

describe('generated contract consistency', () => {
  it('matches the HTTP path and operation counts, auth partition and validation partition', () => {
    const counts = JSON.parse(readFileSync(join(CONTRACT_DIR, 'counts.json'), 'utf8')).openapi;
    const api = JSON.parse(readFileSync(join(CONTRACT_DIR, 'openapi.json'), 'utf8'));
    const methods = new Set(['get', 'put', 'post', 'delete', 'options', 'head', 'patch', 'trace']);
    const operations = Object.values(api.paths).flatMap((path) =>
      Object.entries(path as object).filter(([method]) => methods.has(method)).map(([, op]) => op));
    expect(Object.keys(api.paths)).toHaveLength(counts.paths);
    expect(operations).toHaveLength(counts.operations);
    const ops = operations as Record<string, unknown>[];
    expect(ops.filter((op) => op['x-unvalidated'] === true)).toHaveLength(counts.unvalidated);
    for (const auth of ['public', 'session', 'unguarded']) {
      expect(ops.filter((op) => op['x-auth'] === auth)).toHaveLength(counts[auth]);
    }
    expect(counts.validated + counts.unvalidated).toBe(counts.operations);
    expect(ops.filter((op) => op['x-admin-check'] === true)).toHaveLength(counts.adminHeuristic);
  });

  it('marks a t.Optional route body as not required and a plain one as required', () => {
    const api = JSON.parse(readFileSync(join(CONTRACT_DIR, 'openapi.json'), 'utf8'));
    // src/api/routes/admin.ts: body: t.Optional(t.Object({ reason })); notes.ts: body: t.Object({ title, … }).
    expect(api.paths['/api/admin/impersonate/{userId}'].post.requestBody.required).toBe(false);
    expect(api.paths['/api/tasks/{id}/checkout'].post.requestBody.required).toBe(false);
    expect(api.paths['/api/notes'].post.requestBody.required).toBe(true);
  });
});

describe('pinned capture environment', () => {
  it('drops ambient backend configuration and keeps only plumbing plus CONTRACT_ENV', () => {
    const code = `
      import { applyContractEnv, CONTRACT_ENV } from './contract/scripts/lib.ts';
      applyContractEnv();
      console.log(JSON.stringify({ env: process.env, pinned: CONTRACT_ENV }));
    `;
    const run = spawnSync(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', code], {
      cwd: REPO_ROOT,
      encoding: 'utf8',
      timeout: 10_000,
      env: { PATH: process.env.PATH, HOME: '/contract-home', GATEWAY_MAX_FRAME_BYTES: '10', MASTER_KEY: 'ambient', NODE_ENV: 'production', TZ: 'Pacific/Kiritimati' },
    });
    expect(run.status, run.stderr).toBe(0);
    const { env, pinned } = JSON.parse(run.stdout);
    expect(env).toEqual({ PATH: process.env.PATH, HOME: '/contract-home', ...pinned });
  });
});
