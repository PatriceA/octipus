import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { test } from 'node:test';

const HERE = resolve(import.meta.dirname, '..');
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
    assert.match(readme, new RegExp(`^\\| \`${file.replace(/\./g, '\\.')}\` \\|`, 'm'), `${file} missing from README`);
  }
  for (const reason of [...Object.values(excluded.specs), ...Object.values(excluded.tests).flatMap(Object.values)]) {
    assert.ok(reason.length > 20, 'reason too short');
    assert.ok(readme.includes(reason), `reason not in README: ${reason}`);
  }
  for (const file of Object.keys(excluded.tests)) assert.ok(!(file in excluded.specs), `${file} excluded twice`);
});
