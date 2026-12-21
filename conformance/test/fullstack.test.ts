import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { test } from 'node:test';

const HERE = resolve(import.meta.dirname, '..');
const REPO = resolve(HERE, '..');
const DISABLED_FALLBACK = 'a disabled fallback stays visible and can be enabled from its card';
const excluded = JSON.parse(readFileSync(resolve(HERE, 'fullstack-excluded.json'), 'utf8')) as {
  specs: Record<string, string>;
  tests: Record<string, Record<string, string>>;
};

test('every full-stack exclusion names an existing spec, has a reason and is listed in the README', () => {
  const readme = readFileSync(resolve(HERE, 'README.md'), 'utf8');
  const files = [...Object.keys(excluded.specs), ...Object.keys(excluded.tests)];
  assert.ok(files.length > 0);
  for (const file of files) {
    assert.ok(existsSync(resolve(HERE, '../tests/web', file)), `${file} does not exist`);
    assert.match(readme, new RegExp(`^\\| \`${file.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}\` \\|`, 'm'), `${file} missing from README`);
  }
  for (const reason of [...Object.values(excluded.specs), ...Object.values(excluded.tests).flatMap(Object.values)]) {
    assert.ok(reason.length > 20, 'reason too short');
    assert.ok(readme.includes(reason), `reason not in README: ${reason}`);
  }
  for (const file of Object.keys(excluded.tests)) assert.ok(!(file in excluded.specs), `${file} excluded twice`);
});

test('models exclusions document the actual count and the disabled fallback fixture dependency', () => {
  const models = excluded.tests['models.spec.ts'];
  assert.ok(models);
  assert.match(models[DISABLED_FALLBACK] ?? '', /asserts data and errors its own \/api stubs serve/);

  const readme = readFileSync(resolve(HERE, 'README.md'), 'utf8');
  const row = /^\| `models\.spec\.ts` \| (\d+) tests? \|/m.exec(readme);
  assert.ok(row, 'missing models exclusion count');
  assert.equal(Number(row[1]), Object.keys(models).length);
});

test('Playwright keeps the disabled fallback in Chromium and a real Models case in full-stack', () => {
  const listModels = (project: 'chromium' | 'fullstack') =>
    execFileSync(
      process.execPath,
      ['node_modules/@playwright/test/cli.js', 'test', '(^|/)models\\.spec\\.ts$', '--list', '--reporter=list', `--project=${project}`],
      {
        cwd: REPO,
        encoding: 'utf8',
        env: { ...process.env, E2E_FULLSTACK_API_PORT: project === 'fullstack' ? '1' : '' },
        timeout: 15_000,
      },
    );

  assert.ok(listModels('chromium').includes(DISABLED_FALLBACK));
  const fullstack = listModels('fullstack');
  assert.ok(!fullstack.includes(DISABLED_FALLBACK));
  assert.ok(fullstack.includes('default badge appears for the default model'));
});
