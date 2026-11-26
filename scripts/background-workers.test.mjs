import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { stripTypeScriptTypes } from 'node:module';
import test from 'node:test';
import { runInNewContext } from 'node:vm';

// Exercise the upstream helper without importing index.ts and booting a server.
const source = readFileSync(new URL('../src/index.ts', import.meta.url), 'utf8');
const helper = source.match(/^function backgroundWorkersEnabled\(\): boolean \{\n[\s\S]*?^\}/m)?.[0];
assert.ok(helper, 'upstream backgroundWorkersEnabled helper must exist');
const code = stripTypeScriptTypes(helper);

for (const [name, value, expected] of [
  ['unset preserves workers', undefined, true],
  ['off disables workers', 'off', false],
  ['mixed case disables workers', 'OfF', false],
  ['surrounding whitespace disables workers', ' \tOFF\n', false],
  ['empty preserves workers', '', true],
  ['whitespace preserves workers', ' \t', true],
  ['on preserves workers', 'on', true],
  ['false is not an off alias', 'false', true],
  ['zero is not an off alias', '0', true],
  ['unknown input preserves workers', 'disabled', true],
  ['off prefix is not enough', 'off-now', true],
]) {
  test(name, () => {
    const env = value === undefined ? {} : { OCTIPUS_BACKGROUND_WORKERS: value };
    assert.equal(runInNewContext(`${code}\nbackgroundWorkersEnabled()`, { process: { env } }), expected);
  });
}
