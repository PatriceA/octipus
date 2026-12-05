import { randomUUID } from 'node:crypto';
import { mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { performance } from 'node:perf_hooks';
import { afterEach, describe, expect, test } from 'vitest';
import { type LaneProcess, reapLaneLeftovers, refersTo, teardownLane } from './lane-teardown';

const roots: string[] = [];
afterEach(() => {
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

describe('lane teardown argv boundaries', () => {
  test.each([
    ['', false],
    ['"/wt/lane-a"', true],
    ["'/wt/lane-a'", true],
    ['"/wt/lane-a\'', false],
    ['\'/wt/lane-a"', false],
    ['"/wt/lane-a copy/worker.mjs"', false],
    ['--root=/wt/lane-a\tcopy', false],
    ['/backup/wt/lane-a/worker.mjs', false],
  ])('plain argument %j matches: %s', (arg, expected) => {
    expect(refersTo(arg, '/wt/lane-a')).toBe(expected);
  });

  test('empty directory never matches', () => {
    expect(refersTo('/wt/lane-a', '')).toBe(false);
    expect(refersTo('cd /wt/lane-a', '', true)).toBe(false);
  });

  // Both entry points must interpret argv consistently. PIDs and Docker are
  // injected: this regression never sends signals or touches real containers.
  for (const mode of ['teardown', 'reaper'] as const) {
    test.each([
      ['node', '-c'],
      ['node', '--check'],
      ['worker', '-lc'],
    ])(`${mode} keeps sibling paths in %s %s arguments`, async (executable, option) => {
      const root = mkdtempSync(join(tmpdir(), 'lane-argv-boundaries-'));
      roots.push(root);
      const lane = join(root, 'lane-a');
      mkdirSync(`${lane} copy`);
      const processes: LaneProcess[] = [
        { pid: 999_001, cwd: '/', argv: [executable, option, `${lane} copy/worker.mjs`] },
        { pid: 999_002, cwd: '/', argv: [executable, option, `${lane}/worker.mjs`] },
        { pid: 999_003, cwd: '/', argv: ['sh', '-lc', `cd ${lane} && sleep 300`] },
        { pid: 999_004, cwd: '/', argv: ['sh', '-lc', `node "${lane} copy/worker.mjs"`] },
      ];
      const signalled: number[] = [];
      const deps = {
        docker: async () => null,
        listProcesses: () => processes,
        kill: (pid: number) => { signalled.push(pid); },
        alive: () => false,
      };
      const result = mode === 'teardown'
        ? await teardownLane({ itemId: randomUUID(), worktreePath: lane }, deps)
        : await reapLaneLeftovers(async () => new Set<string>(), { ...deps, root });
      expect(signalled).toEqual([999_002, 999_003]);
      expect(result.killed).toEqual([999_002, 999_003]);
    });
  }

  test('benchmark repeated sibling rejection without a timing threshold', () => {
    const started = performance.now();
    let matches = 0;
    for (let i = 0; i < 10_000; i++) {
      matches += Number(refersTo(`/wt/lane-a copy-${i}/worker.mjs`, '/wt/lane-a'));
    }
    console.info(`lane argv boundary benchmark: 10000 checks, ${(performance.now() - started).toFixed(3)} ms`);
    expect(matches).toBe(0);
  });

  test('reaper finds a gone worktree after an existing worktree in one shell script', async () => {
    const root = mkdtempSync(join(tmpdir(), 'lane-argv-multiple-'));
    roots.push(root);
    const existing = join(root, 'lane-existing');
    const gone = join(root, 'lane-gone');
    mkdirSync(existing);
    const signalled: number[] = [];
    const result = await reapLaneLeftovers(async () => new Set<string>(), {
      root,
      docker: async () => null,
      listProcesses: () => [
        { pid: 999_001, cwd: '/', argv: ['sh', '-c', `cd ${existing}; node ${gone}/worker.mjs`] },
        { pid: 999_002, cwd: '/', argv: ['sh', '-c', `cd ${existing}; node "${gone} copy/worker.mjs"`] },
      ],
      kill: pid => { signalled.push(pid); },
      alive: () => false,
    });
    expect(signalled).toEqual([999_001]);
    expect(result.killed).toEqual([999_001]);
  });

  test('process discovery failure still removes lane Docker resources', async () => {
    const calls: string[][] = [];
    const result = await teardownLane({ itemId: 'item-scan-failure' }, {
      listProcesses: () => { throw new Error('injected process scan failure'); },
      docker: async args => {
        calls.push(args);
        if (args[0] === 'ps') return 'container-owned';
        if (args[0] === 'network' && args[1] === 'ls') return 'network-owned';
        return '';
      },
    });
    expect(result).toEqual({ killed: [], containers: ['container-owned'], networks: ['network-owned'] });
    expect(calls).toEqual([
      ['ps', '-aq', '--filter', 'label=octipus.lane=item-scan-failure'],
      ['network', 'ls', '-q', '--filter', 'label=octipus.lane=item-scan-failure'],
      ['rm', '-f', '-v', 'container-owned'],
      ['network', 'rm', 'network-owned'],
    ]);
  });

  test.each(['', 'bad id', 'bad;id'])('invalid lane id %j never discovers or removes resources', async itemId => {
    // Count calls: teardownLane swallows discovery errors, so a throwing stub alone proves nothing.
    let processScans = 0;
    const dockerCalls: string[][] = [];
    expect(await teardownLane({ itemId }, {
      listProcesses: () => { processScans++; return []; },
      docker: async args => { dockerCalls.push(args); return ''; },
    })).toEqual({ killed: [], containers: [], networks: [] });
    expect(processScans).toBe(0);
    expect(dockerCalls).toEqual([]);
  });
});
