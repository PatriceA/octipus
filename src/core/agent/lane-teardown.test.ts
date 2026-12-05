/**
 * Lane teardown on real processes (Linux) and, when a Docker daemon answers,
 * real labelled networks; the container paths run against a fake docker CLI.
 */
import { type ChildProcess, execFileSync, spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdirSync, mkdtempSync, realpathSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, test } from 'vitest';
import { type DockerRunner, laneEnv, reapLaneLeftovers, refersTo, teardownLane } from './lane-teardown';

const linux = process.platform === 'linux';
const children: ChildProcess[] = [];
const dirs: string[] = [];
afterEach(() => {
  for (const child of children.splice(0)) child.kill('SIGKILL');
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function tempRoot(): string {
  const dir = realpathSync(mkdtempSync(join(tmpdir(), 'lane-teardown-')));
  dirs.push(dir);
  return dir;
}

function sleeper(cwd: string, env: Record<string, string> = {}): ChildProcess {
  const child = spawn('sleep', ['300'], { cwd, env: { PATH: process.env.PATH ?? '/usr/bin:/bin', ...env }, stdio: 'ignore' });
  children.push(child);
  return child;
}

const exited = (child: ChildProcess) => new Promise<boolean>(done => {
  if (child.exitCode !== null || child.signalCode !== null) return done(true);
  const timer = setTimeout(() => done(false), 5_000);
  child.once('exit', () => { clearTimeout(timer); done(true); });
});
const alive = (child: ChildProcess) => child.exitCode === null && child.signalCode === null;
const noDocker: DockerRunner = async () => null;

/** A docker CLI over an in-memory list of labelled containers and networks. */
function fakeDocker(objects: Array<{ id: string; kind: 'container' | 'network'; lane?: string }>) {
  const calls: string[][] = [];
  const pick = (kind: string, args: string[]) => {
    const filter = args[args.indexOf('--filter') + 1] ?? '';
    const [, want] = /^label=octipus\.lane(?:=(.*))?$/.exec(filter) ?? [];
    return objects.filter(o => o.kind === kind && o.lane !== undefined && (want === undefined || o.lane === want));
  };
  const run: DockerRunner = async args => {
    calls.push(args);
    const kind = args[0] === 'network' ? 'network' : 'container';
    const verb = kind === 'network' ? args[1] : args[0];
    if (verb === 'ps' || verb === 'ls') {
      const found = pick(kind, args);
      return args.includes('--format') ? found.map(o => `${o.id}\t${o.lane}`).join('\n') : found.map(o => o.id).join('\n');
    }
    if (verb === 'rm') {
      const ids = args.filter(a => !a.startsWith('-') && a !== 'rm' && a !== 'network');
      for (const id of ids) objects.splice(objects.findIndex(o => o.id === id), 1);
      return ids.join('\n');
    }
    return '';
  };
  return { run, calls, objects };
}

describe('laneEnv', () => {
  test('names the lane and its worktree only inside a lane worktree', () => {
    const root = tempRoot();
    const wt = join(root, 'lane-abc');
    mkdirSync(wt);
    const prev = process.env.OCTIPUS_WORKTREES_DIR;
    process.env.OCTIPUS_WORKTREES_DIR = root;
    try {
      expect(laneEnv({ worktreePath: wt, laneId: 'item-1' })).toEqual({ OCTIPUS_LANE_ID: 'item-1', OCTIPUS_LANE_WORKTREE: wt });
      expect(laneEnv({ worktreePath: wt })).toEqual({});
      expect(laneEnv({ worktreePath: '/etc', laneId: 'item-1' })).toEqual({});
      expect(laneEnv({ worktreePath: wt, laneId: 'x;rm -rf /' })).toEqual({});
    } finally {
      if (prev === undefined) delete process.env.OCTIPUS_WORKTREES_DIR;
      else process.env.OCTIPUS_WORKTREES_DIR = prev;
    }
  });

  test('refersTo stops at a path boundary', () => {
    expect(refersTo('/wt/lane-a', '/wt/lane-a')).toBe(true);
    expect(refersTo('--root=/wt/lane-a/src', '/wt/lane-a')).toBe(true);
    expect(refersTo('/wt/lane-ab', '/wt/lane-a')).toBe(false);
    expect(refersTo('cd /wt/lane-a && npm test', '/wt/lane-a', true)).toBe(true);
    expect(refersTo('cd "/wt/lane-a" && npm test', '/wt/lane-a', true)).toBe(true);
    // QA reproduction: an argv element is one word, so a space continues the path.
    expect(refersTo('/wt/lane-a copy/worker.mjs', '/wt/lane-a')).toBe(false);
    expect(refersTo('--root=/wt/lane-a copy', '/wt/lane-a')).toBe(false);
    expect(refersTo('node "/wt/lane-a copy/worker.mjs"', '/wt/lane-a', true)).toBe(false);
    expect(refersTo("cd '/wt/lane-a copy'", '/wt/lane-a', true)).toBe(false);
    // Review reproductions: siblings and the same tail under another parent.
    expect(refersTo('/wt/lane-a~', '/wt/lane-a')).toBe(false);
    expect(refersTo('/wt/lane-a+old/x', '/wt/lane-a')).toBe(false);
    expect(refersTo('/wt/lane-a@2', '/wt/lane-a')).toBe(false);
    expect(refersTo('/backup/wt/lane-a', '/wt/lane-a')).toBe(false);
    expect(refersTo('/backup/wt/lane-a/src', '/wt/lane-a')).toBe(false);
  });

  test('a process whose cwd is a sibling of the worktree is not the lane\'s', async () => {
    const signalled: number[] = [];
    await teardownLane({ itemId: randomUUID(), worktreePath: '/wt/lane-a' }, {
      docker: noDocker, kill: pid => { signalled.push(pid); }, alive: () => false,
      listProcesses: () => [
        { pid: 999_001, cwd: '/wt/lane-a', argv: [] },
        { pid: 999_002, cwd: '/wt/lane-a/rust', argv: [] },
        { pid: 999_003, cwd: '/wt/lane-a copy', argv: [] },
        { pid: 999_004, cwd: '/wt/lane-a~', argv: [] },
        { pid: 999_005, cwd: '/backup/wt/lane-a', argv: [] },
      ],
    });
    expect(signalled).toEqual([999_001, 999_002]);
  });

  test('a process whose argv names a sibling path with a space is not the lane\'s', async () => {
    const signalled: number[] = [];
    await teardownLane({ itemId: randomUUID(), worktreePath: '/wt/lane-a' }, {
      docker: noDocker, kill: pid => { signalled.push(pid); }, alive: () => false,
      listProcesses: () => [
        { pid: 999_001, cwd: '/', argv: ['node', '/wt/lane-a copy/worker.mjs'] },
        { pid: 999_002, cwd: '/', argv: ['node', '/wt/lane-a/worker.mjs'] },
        { pid: 999_003, cwd: '/', argv: ['sh', '-c', 'cd /wt/lane-a && npm test'] },
        { pid: 999_004, cwd: '/', argv: ['sh', '-c', 'node "/wt/lane-a copy/worker.mjs"'] },
      ],
    });
    expect(signalled).toEqual([999_002, 999_003]);
  });

  test('the reaper leaves a sibling of a gone lane worktree alone', async () => {
    const root = tempRoot();
    mkdirSync(join(root, 'lane-a copy'));
    const signalled: number[] = [];
    await reapLaneLeftovers(async () => new Set(), {
      root, docker: noDocker, kill: pid => { signalled.push(pid); }, alive: () => false,
      listProcesses: () => [
        { pid: 999_001, cwd: '/', argv: ['node', `${root}/lane-a copy/worker.mjs`] },
        { pid: 999_002, cwd: `${root}/lane-a+old`, argv: [] },
        { pid: 999_003, cwd: '/', argv: ['node', `${root}/lane-a/worker.mjs`] },
        { pid: 999_004, cwd: `${root}/lane-a/src`, argv: [] },
      ],
    });
    expect(signalled).toEqual([999_003, 999_004]);
  });
});

describe.runIf(linux)('teardownLane on real processes', () => {
  test('kills a process started in the lane worktree and leaves an unrelated one alone', async () => {
    const root = tempRoot();
    const lane = join(root, 'lane-1');
    const sibling = join(root, 'lane-10'); // shares the prefix, not the lane
    mkdirSync(lane);
    mkdirSync(sibling);
    const inLane = sleeper(lane);
    const unrelated = sleeper(sibling);
    const result = await teardownLane({ itemId: randomUUID(), worktreePath: lane }, { docker: noDocker });
    expect(await exited(inLane)).toBe(true);
    expect(result.killed).toContain(inLane.pid);
    expect(alive(unrelated)).toBe(true);
    expect(result.killed).not.toContain(unrelated.pid);
  });

  test('kills a process carrying the lane id anywhere, and SIGKILLs one that ignores SIGTERM', async () => {
    const root = tempRoot();
    const id = randomUUID();
    const tagged = sleeper(root, { OCTIPUS_LANE_ID: id });
    const stubborn = spawn('sh', ['-c', 'trap "" TERM; while :; do sleep 1; done'], { cwd: root, env: { PATH: process.env.PATH ?? '/usr/bin:/bin', OCTIPUS_LANE_ID: id }, stdio: 'ignore' });
    children.push(stubborn);
    const other = sleeper(root, { OCTIPUS_LANE_ID: randomUUID() });
    await new Promise(r => setTimeout(r, 200)); // let the trap install
    await teardownLane({ itemId: id }, { docker: noDocker, graceMs: 300 });
    expect(await exited(tagged)).toBe(true);
    expect(await exited(stubborn)).toBe(true);
    expect(alive(other)).toBe(true);
  });

  test('never kills the server itself, even when it runs from the lane worktree', async () => {
    const lane = process.cwd();
    const signalled: number[] = [];
    const result = await teardownLane({ itemId: randomUUID(), worktreePath: lane }, {
      docker: noDocker, kill: pid => { signalled.push(pid); }, alive: () => false,
      listProcesses: () => [{ pid: process.pid, cwd: lane, argv: [] }, { pid: process.ppid, cwd: lane, argv: [] }, { pid: 999_999, cwd: lane, argv: [] }],
    });
    expect(signalled).toEqual([999_999]);
    expect(result.killed).toEqual([999_999]);
  });
});

describe('teardownLane on containers', () => {
  test('removes only containers and networks labelled with this lane', async () => {
    const id = randomUUID();
    const docker = fakeDocker([
      { id: 'c-mine', kind: 'container', lane: id },
      { id: 'c-other-lane', kind: 'container', lane: randomUUID() },
      { id: 'c-unlabelled', kind: 'container' },
      { id: 'n-mine', kind: 'network', lane: id },
      { id: 'n-unlabelled', kind: 'network' },
    ]);
    const result = await teardownLane({ itemId: id }, { docker: docker.run, listProcesses: () => [] });
    expect(result.containers).toEqual(['c-mine']);
    expect(result.networks).toEqual(['n-mine']);
    expect(docker.objects.map(o => o.id)).toEqual(['c-other-lane', 'c-unlabelled', 'n-unlabelled']);
  });

  test('docker missing: nothing removed, nothing thrown', async () => {
    const result = await teardownLane({ itemId: randomUUID() }, { docker: noDocker, listProcesses: () => [] });
    expect(result).toEqual({ killed: [], containers: [], networks: [] });
  });
});

const dockerUp = (() => {
  try { execFileSync('docker', ['info', '--format', '{{.ServerVersion}}'], { stdio: 'ignore', timeout: 10_000 }); return true; } catch { return false; }
})();

describe.runIf(dockerUp)('teardownLane on a real Docker daemon', () => {
  test('removes the labelled network of this lane and leaves another lane\'s', async () => {
    const id = randomUUID();
    const other = randomUUID();
    const mine = `octipus-lane-test-${id.slice(0, 8)}`;
    const theirs = `octipus-lane-test-${other.slice(0, 8)}`;
    execFileSync('docker', ['network', 'create', '--label', `octipus.lane=${id}`, '--label', 'octipus-lane-test=1', mine], { stdio: 'ignore' });
    execFileSync('docker', ['network', 'create', '--label', `octipus.lane=${other}`, '--label', 'octipus-lane-test=1', theirs], { stdio: 'ignore' });
    try {
      const result = await teardownLane({ itemId: id }, { listProcesses: () => [] });
      expect(result.networks).toHaveLength(1);
      const left = execFileSync('docker', ['network', 'ls', '--filter', 'label=octipus-lane-test=1', '--format', '{{.Name}}'], { encoding: 'utf8' });
      expect(left.trim().split('\n')).toEqual([theirs]);
    } finally {
      for (const name of [mine, theirs]) {
        try { execFileSync('docker', ['network', 'rm', name], { stdio: 'ignore' }); } catch { /* already removed by the teardown */ }
      }
    }
  });
});

describe('reapLaneLeftovers', () => {
  test('stops leftovers of inactive lanes and gone worktrees; keeps active lanes and foreign labels', async () => {
    const root = tempRoot();
    mkdirSync(join(root, 'lane-live'));
    const [done, active] = [randomUUID(), randomUUID()];
    const docker = fakeDocker([
      { id: 'c-done', kind: 'container', lane: done },
      { id: 'c-active', kind: 'container', lane: active },
      { id: 'c-foreign', kind: 'container', lane: 'not-an-item-id' },
      { id: 'n-done', kind: 'network', lane: done },
    ]);
    const signalled: number[] = [];
    const asked: string[][] = [];
    const result = await reapLaneLeftovers(async ids => { asked.push(ids); return new Set([active]); }, {
      root, docker: docker.run, kill: pid => { signalled.push(pid); }, alive: () => false,
      listProcesses: () => [
        { pid: 101, cwd: '/', argv: [], laneId: done },
        { pid: 102, cwd: '/', argv: [], laneId: active },
        { pid: 103, cwd: join(root, 'lane-gone', 'src'), argv: [] },
        { pid: 104, cwd: '/', argv: ['node', `${join(root, 'lane-gone')}/x.js`] },
        { pid: 105, cwd: join(root, 'lane-live'), argv: [] },
        { pid: 106, cwd: '/home', argv: ['vim'] },
      ],
    });
    expect(signalled.sort()).toEqual([101, 103, 104]);
    expect(result.containers).toEqual(['c-done']);
    expect(result.networks).toEqual(['n-done']);
    expect(docker.objects.map(o => o.id)).toEqual(['c-active', 'c-foreign']);
    expect(asked[0].sort()).toEqual([done, active].sort());
  });
});
