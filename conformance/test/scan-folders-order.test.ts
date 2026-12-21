import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, it } from 'node:test';
import { diff } from '../src/compare.ts';
import { sortUnorderedArrays } from '../src/normalize.ts';

// The two rows of 46-documents-native http[105]: the default label is the work path, whose collation order vs
// `Scanner` depends on TMPDIR (see RULES.unorderedArrays).
const scanner = {
  createdAt: '<time>', defaultProtectionLevel: 2, enabled: false, filed: 0, id: '<uuid:10>', label: 'Scanner',
  lastError: null, lastScanAt: null, path: '<work>/scan-in', workspaceId: '<uuid:5>',
};
const other = {
  createdAt: '<time>', defaultProtectionLevel: null, enabled: true, filed: 0, id: '<uuid:11>', label: '<work>/scan-other',
  lastError: null, lastScanAt: null, path: '<work>/scan-other', workspaceId: '<uuid:5>',
};
const record = (response: unknown, path = '/api/scan-folders', method = 'GET', concurrent = false) =>
  ({ http: sortUnorderedArrays([{ method, path, status: 200, response }], concurrent) });

describe('scan-folders list order follows TMPDIR, not behaviour', () => {
  it('accepts both list orders in sequential and concurrent scenarios', () => {
    for (const concurrent of [false, true]) {
      assert.deepEqual(diff(record([scanner, other], undefined, undefined, concurrent), record([other, scanner], undefined, undefined, concurrent)), []);
    }
    assert.deepEqual(diff(record([scanner, other], '/api/scan-folders?x=1'), record([other, scanner], '/api/scan-folders?x=1')), []);
  });

  it('still reports changed, wrong-id, duplicate, missing and extra rows', () => {
    const expected = record([scanner, other]);
    for (const actual of [
      [other, { ...scanner, enabled: true }],
      [other, { ...scanner, label: 'Scanner2' }],
      [{ ...other, id: '<uuid:12>' }, scanner],
      [scanner, scanner],
      [other, other],
      [scanner],
      [other],
      [],
      [other, scanner, scanner],
      null,
      { rows: [scanner, other] },
    ]) assert.ok(diff(expected, record(actual)).length > 0, JSON.stringify(actual));
    // Duplicates keep their multiplicity.
    assert.deepEqual(diff(record([scanner, scanner, other]), record([scanner, other, scanner])), []);
  });

  it('leaves other methods, detail and lookalike paths and other endpoints ordered', () => {
    for (const [path, method] of [
      ['/api/scan-folders', 'POST'], ['/api/scan-folders', 'PATCH'], ['/api/scan-folders/id', 'GET'],
      ['/api/scan-folders/', 'GET'], ['/api/scan-folders-extra', 'GET'], ['/api/documents', 'GET'], ['/api/notes', 'GET'],
    ]) {
      assert.ok(diff(record([scanner, other], path, method), record([other, scanner], path, method)).length > 0, `${method} ${path}`);
    }
  });

  it('the recorded baseline is already in canonical order, so no re-record is needed', () => {
    const http = JSON.parse(readFileSync(join(import.meta.dirname, '../baseline/46-documents-native.json'), 'utf8')).http;
    assert.deepEqual(sortUnorderedArrays(http, false), http);
    assert.deepEqual(http[105].response, [scanner, other]);
  });
});
