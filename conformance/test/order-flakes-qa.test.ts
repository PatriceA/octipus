import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import { compareDirs, diff } from '../src/compare.ts';
import { canonicalWsFrames, normalize, sortUnorderedArrays } from '../src/normalize.ts';

const credential = (name: string) => ({ name, category: 'api', isActive: true });
const a = credential('conf_vault_a');
const b = credential('conf_vault_b');
const c = credential('conf_vault_c');
const list = (credentials: unknown, method = 'GET', path = '/api/vault') => ({
  method, path, status: 200, response: { credentials, total: 3 },
});
const event = (type: string, text: string, dir = 'in') => ({
  dir, data: { type: 'event', event: { type, text } },
});
const narration = (text: string) => event('swarm.narration', text);

describe('QA: vault and narration ordering boundaries', () => {
  it('accepts every three-credential permutation in sequential and concurrent scenarios without mutation', () => {
    const permutations = [[a, b, c], [a, c, b], [b, a, c], [b, c, a], [c, a, b], [c, b, a]];
    for (const concurrent of [false, true]) {
      const expected = sortUnorderedArrays([list([a, b, c])], concurrent);
      for (const credentials of permutations) {
        const input = [list(credentials)];
        const before = structuredClone(input);
        assert.deepEqual(sortUnorderedArrays(input, concurrent), expected);
        assert.deepEqual(input, before);
      }
    }
  });

  it('preserves multiplicity, payload changes, status and non-list response fields', () => {
    const expected = sortUnorderedArrays([list([a, b, c])], false);
    for (const input of [
      list([a, b]), list([a, a, c]), list([a, b, c, c]),
      list([a, b, { ...c, isActive: false }]),
      { ...list([a, b, c]), status: 403 },
      { ...list([a, b, c]), response: { credentials: [a, b, c], total: 4 } },
    ]) assert.ok(diff(expected, sortUnorderedArrays([input], false)).length > 0);
  });

  it('keeps malformed and empty response shapes, methods and neighboring routes intact', () => {
    const malformed = [null, 7, 'bad', [], {}, { credentials: null }, { credentials: {} }, { credentials: [] }];
    for (const response of malformed) {
      const input = [{ method: 'GET', path: '/api/vault', response }];
      assert.deepEqual(sortUnorderedArrays(input, false), input);
    }
    for (const [method, path] of [
      ['POST', '/api/vault'], ['GET', '/api/vaults'], ['GET', '/api/vault/item'],
      ['GET', '/api/vault/'], ['GET', '/api/vault-extra'],
    ]) {
      const input = [list([c, b, a], method, path)];
      assert.deepEqual(sortUnorderedArrays(input, false), input);
    }
    const query = sortUnorderedArrays([list([c, b, a], 'GET', '/api/vault?workspaceId=workspace')], false);
    assert.deepEqual(query[0].response.credentials, [a, b, c]);
  });

  it('accepts every narration interleaving while preserving both streams and original input', () => {
    const agent = [event('agent.event', 'running'), event('agent.iteration', '1')];
    const narrations = [narration('spawn'), narration('complete')];
    const expected = canonicalWsFrames([...agent, ...narrations]);
    // Choose two narration positions among four frames; both source orders stay fixed.
    for (let first = 0; first < 3; first++) {
      for (let second = first + 1; second < 4; second++) {
        let ai = 0;
        const input = Array.from({ length: 4 }, (_, i) => i === first ? narrations[0] : i === second ? narrations[1] : agent[ai++]);
        const before = structuredClone(input);
        assert.deepEqual(canonicalWsFrames(input), expected);
        assert.deepEqual(input, before);
      }
    }
    for (const input of [
      [...agent, narration('complete'), narration('spawn')],
      [...agent, narration('spawn')],
      [...agent, ...narrations, narration('complete')],
      [...agent, narration('changed'), narration('complete')],
      [agent[1], agent[0], ...narrations],
      [...agent, event('swarm.narration', 'spawn', 'out'), narration('complete')],
    ]) assert.ok(diff(expected, canonicalWsFrames(input)).length > 0);
    assert.deepEqual(canonicalWsFrames([]), []);
  });

  it('does not throw on malformed frames or apply narration grouping outside event envelopes', () => {
    const malformed = [null, 7, 'bad', {}, { type: 'event' }, { type: 'event', event: null }];
    for (const data of malformed) {
      assert.deepEqual(canonicalWsFrames([{ dir: 'in', data }]), [{ dir: 'in', data }]);
    }
    const raw = (text: string) => ({ dir: 'in', data: { type: 'swarm.narration', text } });
    assert.notDeepEqual(canonicalWsFrames([raw('spawn'), raw('complete')]), canonicalWsFrames([raw('complete'), raw('spawn')]));
  });

  it('compares serialized HTTP and WS recordings together and still detects real regressions', () => {
    const root = mkdtempSync(join(tmpdir(), 'order-flakes-qa-'));
    try {
      const baseline = join(root, 'baseline');
      const run = join(root, 'run');
      mkdirSync(baseline);
      mkdirSync(run);
      const record = (credentials: unknown[], frames: ReturnType<typeof narration>[]) => {
        const normalized = normalize({ http: [list(credentials)], ws: [{ path: '/gateway', frames: canonicalWsFrames(frames) }] }, { ids: new Map(), replace: [] }) as { http: ReturnType<typeof list>[] };
        return { ...normalized, http: sortUnorderedArrays(normalized.http, false) };
      };
      const running = event('agent.event', 'running');
      const write = (dir: string, value: unknown) => writeFileSync(join(dir, 'order.json'), JSON.stringify(value));
      write(baseline, record([a, b, c], [narration('spawn'), running, narration('complete')]));
      write(run, record([c, b, a], [running, narration('spawn'), narration('complete')]));
      assert.equal(compareDirs(baseline, run, () => {}), 0);
      write(run, record([c, b, a], [running, narration('complete'), narration('spawn')]));
      assert.equal(compareDirs(baseline, run, () => {}), 1);
      write(run, record([c, b, b], [running, narration('spawn'), narration('complete')]));
      assert.equal(compareDirs(baseline, run, () => {}), 1);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it('benchmarks 1000 isolated HTTP and WS canonicalizations without timing thresholds', (t) => {
    const start = performance.now();
    for (let i = 0; i < 1000; i++) {
      assert.deepEqual(sortUnorderedArrays([list([c, b, a])], false)[0].response.credentials, [a, b, c]);
      assert.deepEqual(canonicalWsFrames([narration('spawn'), event('agent.event', 'running')]), canonicalWsFrames([event('agent.event', 'running'), narration('spawn')]));
    }
    t.diagnostic(`1000 isolated order canonicalizations: ${(performance.now() - start).toFixed(2)} ms (observational)`);
  });
});
