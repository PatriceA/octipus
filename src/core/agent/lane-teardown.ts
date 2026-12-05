/**
 * Lane teardown: nothing a pipeline lane started for testing outlives it.
 *
 * Every process a lane stage spawns carries `OCTIPUS_LANE_ID` (the plan item
 * id) and `OCTIPUS_LANE_WORKTREE` (its worktree); tests label the containers
 * and networks they start with `octipus.lane=$OCTIPUS_LANE_ID`. When a stage
 * ends and when the lane finishes, `teardownLane` kills the lane's processes
 * (cwd or argv inside the worktree, or the lane id in their environment) and
 * removes its labelled containers and networks. `reapLaneLeftovers` does the
 * same from the orphan reaper for lanes whose worktree is gone or whose item
 * is no longer active. The Octipus server and its ancestors are never touched.
 */
import { execFile } from 'node:child_process';
import { existsSync, readdirSync, readFileSync, readlinkSync } from 'node:fs';
import { basename, join, resolve } from 'node:path';
import { isValidWorktreeId, worktreeCwdOverride, worktreesRoot } from '@/core/swarm/worktree';
import { coreLogger } from '@/utils/logger';

export const LANE_LABEL = 'octipus.lane';
const SAFE_ID = /^[A-Za-z0-9._-]{1,128}$/;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/** The env a lane stage's processes get, from the stage context's metadata; empty outside a lane. */
export function laneEnv(metadata: Record<string, unknown> | undefined): Record<string, string> {
  const id = metadata?.laneId;
  const worktree = worktreeCwdOverride(metadata);
  return typeof id === 'string' && SAFE_ID.test(id) && worktree ? { OCTIPUS_LANE_ID: id, OCTIPUS_LANE_WORKTREE: worktree } : {};
}

export interface LaneProcess { pid: number; cwd: string; argv: string[]; laneId?: string }
export interface TeardownResult { killed: number[]; containers: string[]; networks: string[] }
export type DockerRunner = (args: string[]) => Promise<string | null>;

export interface TeardownDeps {
  /** Processes to consider (default: Linux `/proc`). */
  listProcesses?: () => LaneProcess[];
  /** `docker <args>` stdout, or null when docker is missing or failed (default: the docker CLI). */
  docker?: DockerRunner;
  kill?: (pid: number, signal: NodeJS.Signals) => void;
  alive?: (pid: number) => boolean;
  graceMs?: number;
}

/**
 * True when `text` names `dir` itself or something inside it, as a whole path:
 * not a sibling (`dir-other`, `dir copy`, `dir~`) and not the same tail under
 * another parent (`/backup/dir`). `dir` may start the text or follow `=`, `:`
 * or a quote (`--root=dir`); it must end the text or be followed by `/` or
 * `:;,)`. A quoted `dir` must close with the same quote.
 * `shell` marks a shell script (the argument after `sh -c`): there whitespace
 * also separates words (`cd dir && …`). A plain argv element is one word, so
 * `dir copy/worker.mjs` there is a sibling path, not `dir`.
 */
export function refersTo(text: string, dir: string, shell = false): boolean {
  if (!dir) return false;
  const before = shell ? /[\s"'=:]/ : /["'=:]/;
  const after = shell ? /[/\s:;,)]/ : /[/:;,)]/;
  for (let at = text.indexOf(dir); at >= 0; at = text.indexOf(dir, at + 1)) {
    const prev = text[at - 1];
    const next = text[at + dir.length];
    if (prev !== undefined && !before.test(prev)) continue;
    if (prev === '"' || prev === "'" ? next === prev || next === '/' : next === undefined || after.test(next)) return true;
  }
  return false;
}

/**
 * Only a shell's `-c` / `-lc` / `-ec` … takes a script; `node -c file` or a
 * worker's `-lc file` take one plain path.
 * ponytail: argv[0] only; wrappers (`env sh -c`, `sudo bash -c`) fall back to
 * plain-word rules, add wrapper skipping if lanes ever spawn shells that way.
 */
const SHELL = /^(?:ba|da|z|k|a)?sh$/;
const argvRefersTo = (argv: string[], dir: string) => {
  const shell = SHELL.test(basename(argv[0] ?? ''));
  return argv.some((arg, i) => refersTo(arg, dir, shell && i > 1 && /^-[A-Za-z]*c$/.test(argv[i - 1] ?? '')));
};

/** A process cwd is one exact path: inside `dir` or not, no argv heuristics. */
const cwdIn = (cwd: string, dir: string) => cwd === dir || cwd.startsWith(dir.endsWith('/') ? dir : `${dir}/`);

function readProc(pid: number): LaneProcess | null {
  try {
    const argv = readFileSync(`/proc/${pid}/cmdline`, 'utf8').split('\0').filter(Boolean);
    let cwd = '';
    try { cwd = readlinkSync(`/proc/${pid}/cwd`).replace(/ \(deleted\)$/, ''); } catch { /* another user's process */ }
    let laneId: string | undefined;
    try { laneId = /(?:^|\0)OCTIPUS_LANE_ID=([^\0]*)/.exec(readFileSync(`/proc/${pid}/environ`, 'utf8'))?.[1]; } catch { /* not ours */ }
    return { pid, cwd, argv, laneId };
  } catch {
    return null; // exited while scanning
  }
}

function ppidOf(pid: number): number {
  try {
    // `pid (comm) state ppid …`: comm may hold spaces and parens, so read after the last ')'.
    const stat = readFileSync(`/proc/${pid}/stat`, 'utf8');
    return Number(stat.slice(stat.lastIndexOf(')') + 2).split(' ')[1]) || 0;
  } catch {
    return 0;
  }
}

/** The server and every process above it: launched from a lane worktree, they still must survive. */
function protectedPids(): Set<number> {
  const keep = new Set<number>([process.pid]);
  for (let pid = process.ppid; pid > 1 && !keep.has(pid); pid = ppidOf(pid)) keep.add(pid);
  return keep;
}

// ponytail: Linux /proc only; on other platforms processes are not reaped (containers still are). Add a `ps` reader when needed.
function procProcesses(): LaneProcess[] {
  if (process.platform !== 'linux' || !existsSync('/proc')) return [];
  const out: LaneProcess[] = [];
  for (const name of readdirSync('/proc')) {
    if (!/^\d+$/.test(name)) continue;
    const proc = readProc(Number(name));
    if (proc) out.push(proc);
  }
  return out;
}

const dockerCli: DockerRunner = args => new Promise(done => {
  execFile('docker', args, { timeout: 20_000, maxBuffer: 4 * 1024 * 1024 }, (err, stdout) => {
    // No docker installed: nothing to clean, silently. Anything else is worth a line.
    if (err && (err as NodeJS.ErrnoException).code !== 'ENOENT') coreLogger.debug({ err: err.message, args: args.slice(0, 2) }, 'Lane teardown: docker call failed');
    done(err ? null : stdout);
  });
});

const isAlive = (pid: number) => {
  try { process.kill(pid, 0); return true; } catch { return false; }
};

/** SIGTERM, then SIGKILL whatever is still there after the grace period. Never the server or its ancestors. */
async function killAll(pids: number[], deps: TeardownDeps): Promise<number[]> {
  const keep = protectedPids();
  const targets = [...new Set(pids)].filter(pid => !keep.has(pid));
  const kill = deps.kill ?? ((pid, signal) => process.kill(pid, signal));
  const alive = deps.alive ?? isAlive;
  const signalled = targets.filter(pid => {
    try { kill(pid, 'SIGTERM'); return true; } catch { return false; }
  });
  const deadline = Date.now() + (deps.graceMs ?? 2_000);
  while (signalled.some(alive) && Date.now() < deadline) await new Promise(r => setTimeout(r, 100));
  for (const pid of signalled.filter(alive)) {
    try { kill(pid, 'SIGKILL'); } catch { /* gone in between */ }
  }
  return signalled;
}

const lines = (out: string | null) => (out ?? '').split('\n').map(line => line.trim()).filter(Boolean);

async function removeLabelled(docker: DockerRunner, filter: string): Promise<Pick<TeardownResult, 'containers' | 'networks'>> {
  const containers = lines(await docker(['ps', '-aq', '--filter', filter]));
  const networks = lines(await docker(['network', 'ls', '-q', '--filter', filter]));
  // Containers first: a network in use cannot be removed.
  const removedContainers = containers.length && (await docker(['rm', '-f', '-v', ...containers])) !== null ? containers : [];
  const removedNetworks = networks.length && (await docker(['network', 'rm', ...networks])) !== null ? networks : [];
  return { containers: removedContainers, networks: removedNetworks };
}

/**
 * Kill the lane's processes and remove its labelled containers and networks.
 * Never throws: a teardown that fails is logged, and the orphan reaper retries.
 */
export async function teardownLane(lane: { itemId: string; worktreePath?: string }, deps: TeardownDeps = {}): Promise<TeardownResult> {
  const result: TeardownResult = { killed: [], containers: [], networks: [] };
  if (!SAFE_ID.test(lane.itemId)) return result;
  try {
    const dir = lane.worktreePath ? resolve(lane.worktreePath) : null;
    const pids = (deps.listProcesses ?? procProcesses)()
      .filter(proc => proc.laneId === lane.itemId || (dir && (cwdIn(proc.cwd, dir) || argvRefersTo(proc.argv, dir))))
      .map(proc => proc.pid);
    result.killed = await killAll(pids, deps);
  } catch (err) {
    coreLogger.warn({ err, itemId: lane.itemId }, 'Lane teardown could not stop its processes');
  }
  try {
    Object.assign(result, await removeLabelled(deps.docker ?? dockerCli, `label=${LANE_LABEL}=${lane.itemId}`));
  } catch (err) {
    coreLogger.warn({ err, itemId: lane.itemId }, 'Lane teardown could not remove its containers');
  }
  return result;
}

export const removedAnything = (r: TeardownResult) => r.killed.length + r.containers.length + r.networks.length > 0;

/**
 * Orphan-reaper pass: processes and labelled containers/networks of lanes
 * whose worktree is gone or whose plan item is no longer active. Lane ids
 * that are not plan-item ids (UUIDs) are left alone: they are not ours.
 */
export async function reapLaneLeftovers(
  isActive: (itemIds: string[]) => Promise<Set<string>>,
  deps: TeardownDeps & { root?: string } = {},
): Promise<TeardownResult> {
  const result: TeardownResult = { killed: [], containers: [], networks: [] };
  const root = resolve(deps.root ?? worktreesRoot());
  const laneDir = new RegExp(`${root.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}/(lane-[A-Za-z0-9._-]+)`, 'g');
  const docker = deps.docker ?? dockerCli;
  try {
    const procs = (deps.listProcesses ?? procProcesses)();
    const listed = (out: string | null) => lines(out).map(line => line.split('\t')).filter(([, id]) => id && UUID.test(id)) as [string, string][];
    const fmt = `{{.ID}}\t{{.Label "${LANE_LABEL}"}}`;
    const containers = listed(await docker(['ps', '-a', '--filter', `label=${LANE_LABEL}`, '--format', fmt]));
    const networks = listed(await docker(['network', 'ls', '--filter', `label=${LANE_LABEL}`, '--format', fmt]));
    const ids = [...new Set([...procs.map(proc => proc.laneId), ...containers.map(([, id]) => id), ...networks.map(([, id]) => id)]
      .filter((id): id is string => !!id && UUID.test(id)))];
    // ponytail: an item missing from this database counts as inactive; a second install sharing the host would lose its lane leftovers.
    const active = ids.length ? await isActive(ids) : new Set<string>();
    const gone = (id: string | undefined) => !!id && UUID.test(id) && !active.has(id);
    // A lane dir named in the text whose worktree is gone; `refers` rejects siblings (`lane-a copy`, `lane-a+old`).
    const goneDir = (text: string, refers: (text: string, dir: string) => boolean) => [...text.matchAll(laneDir)].some(([, name]) =>
      !!name && isValidWorktreeId(name) && !existsSync(join(root, name)) && refers(text, join(root, name)));
    result.killed = await killAll(procs.filter(proc => gone(proc.laneId) || goneDir(proc.cwd, cwdIn)
      || goneDir(proc.argv.join('\0'), (_, dir) => argvRefersTo(proc.argv, dir))).map(proc => proc.pid), deps);
    const doomedContainers = containers.filter(([, id]) => gone(id)).map(([cid]) => cid);
    const doomedNetworks = networks.filter(([, id]) => gone(id)).map(([nid]) => nid);
    if (doomedContainers.length && (await docker(['rm', '-f', '-v', ...doomedContainers])) !== null) result.containers = doomedContainers;
    if (doomedNetworks.length && (await docker(['network', 'rm', ...doomedNetworks])) !== null) result.networks = doomedNetworks;
  } catch (err) {
    coreLogger.warn({ err }, 'Lane leftover reaper pass failed');
  }
  if (removedAnything(result)) coreLogger.info(result, 'Lane leftover reaper — removed processes and containers of finished lanes');
  return result;
}
