import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { describe, it } from 'node:test';
import { createContext, runInContext } from 'node:vm';

const source = readFileSync(new URL('../scripts/shift-clock.mjs', import.meta.url), 'utf8');

// Every case owns its Date global and environment. No wall-clock waits or shared mutations.
function clock(shift: string | undefined, iso = '2026-12-31T23:59:59.999Z') {
  const context = createContext({ process: { env: shift === undefined ? {} : { CONFORMANCE_CLOCK_SHIFT_MS: shift } } });
  runInContext(`const epoch = ${Date.parse(iso)}; Date.now = () => epoch; const originalDate = Date;`, context);
  runInContext(source, context);
  return (expression: string): unknown => runInContext(expression, context);
}

describe('isolated shifted recording clock', () => {
  it('leaves Date untouched for an absent, empty, zero or non-numeric shift', () => {
    for (const shift of [undefined, '', '0', 'not-a-number']) {
      const read = clock(shift);
      assert.equal(read('Date === originalDate'), true, String(shift));
      assert.equal(read('Date.now()'), Date.parse('2026-12-31T23:59:59.999Z'));
    }
  });

  it('crosses UTC year and leap-day boundaries in either direction', () => {
    for (const [iso, shift, expected] of [
      ['2026-12-31T23:59:59.999Z', '1', '2027-01-01T00:00:00.000Z'],
      ['2027-01-01T00:00:00.000Z', '-1', '2026-12-31T23:59:59.999Z'],
      ['2028-03-01T00:00:00.000Z', '-86400000', '2028-02-29T00:00:00.000Z'],
    ]) {
      const read = clock(shift, iso);
      assert.equal(read('Date.now()'), Date.parse(expected));
      assert.equal(read('new Date().toISOString()'), expected);
      assert.equal(read('Date() === new originalDate(Date.now()).toString()'), true);
      assert.equal(read('new Date() instanceof Date && new Date() instanceof originalDate'), true);
    }
  });

  it('preserves explicit dates, invalid dates, static methods and subclasses', () => {
    const read = clock('10800000');
    assert.equal(read('new Date(0).toISOString()'), '1970-01-01T00:00:00.000Z');
    assert.equal(read('new Date("2026-11-25T00:00:00Z").toISOString()'), '2026-11-25T00:00:00.000Z');
    assert.equal(read('Number.isNaN(new Date("invalid").getTime())'), true);
    assert.equal(read('Date.parse === originalDate.parse && Date.UTC === originalDate.UTC'), true);
    assert.equal(read('Date.UTC(2026, 0, 1)'), Date.UTC(2026, 0, 1));
    assert.equal(read('class ChildDate extends Date {}; new ChildDate() instanceof ChildDate'), true);
    assert.equal(read('new ChildDate().getTime()'), Date.parse('2027-01-01T02:59:59.999Z'));
  });

  it('does not leak a shifted clock between isolated installs', () => {
    const host = clock('10800000');
    const visitor = clock('10800000');
    const control = clock(undefined);
    assert.equal(host('Date.now()'), visitor('Date.now()'));
    assert.equal(Number(host('Date.now()')) - Number(control('Date.now()')), 10800000);
    assert.equal(control('Date === originalDate'), true);
  });
});
