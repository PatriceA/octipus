/**
 * Parallel plan-item lanes: the data a lane carries, and how an item's
 * `touches` declaration is read. Shared by the scheduler
 * (`core/agent/pipeline-lanes.ts`), the plan tools and the web pipeline view.
 * See docs/plans/parallel-pipeline-requirements.md.
 */

/** Where one scheduled item is (R7). Stored on `plan_items.lane`. */
export interface LaneState {
  state: 'queued' | 'running' | 'blocked' | 'merging' | 'gating' | 'done' | 'failed';
  /** The loop-body stage the lane is in (node name). */
  stage?: string;
  worktree?: LaneWorktree;
  /** Why the item is not running yet (`queued (waiting for …)`). */
  queueReason?: string;
  mergeState?: 'none' | 'merging' | 'gating' | 'merged' | 'conflict' | 'gate_failed';
  /** Requeued to run alone after a conflict or a red post-merge gate (R4). */
  serial?: boolean;
  /** How many times a failed merge sent the item back (bounded by `MAX_LANE_REQUEUES`). */
  requeues?: number;
  /** Conflict or gate failure the next body pass must fix (R4). */
  evidence?: string;
  /** The walker state at the lane's last stage boundary: resume continues here. */
  walk?: Record<string, unknown>;
  /** What stopped only this lane (R5): a decision, an approval, a refusal, an error. */
  block?: { kind: 'paused' | 'failed'; reason: string; at: string };
  /** The body passed QA; a restart during merge or gate merges it again without re-running it. */
  passedOutput?: string;
  /**
   * The merge intent: run-branch commit before this lane's merge, the merge commit and the run branch.
   * A restart rolls back only when the checkout is on `runBranch` at `mergeHead`. Cleared once the
   * post-merge gates confirm green; `mergeHead` then stays as the new green commit until the item is done.
   */
  preMerge?: string;
  mergeHead?: string;
  runBranch?: string;
  /** Set by the user (`update_pipeline_items` resumeLanes): continue this blocked lane. */
  resumeRequested?: boolean;
  updatedAt?: string;
}

export interface LaneWorktree {
  id: string;
  path: string;
  branch: string;
  baseSha: string;
  repoRoot: string;
}

/**
 * Named resources and paths that never run beside anything else, whatever an
 * item declares: schema migrations, recorded baselines and the plan document.
 * Matched after normalization with the same glob rules as `touches`.
 */
export const ALWAYS_SERIAL_TOUCHES = [
  'db-schema',
  'schema-migrations',
  'recorded-baseline',
  'conformance-baseline',
  'plan-document',
  'src/db/migrations/**',
  'rust/crates/octipus-db/migrations/**',
  'src/db/schema/**',
  'eval/results/**',
  '*baseline*.json',
  'scripts/*baseline*.json',
  'docs/plans/**',
] as const;

/**
 * Normalize one `touches` entry to a repo-relative POSIX path or glob.
 *
 * `./a//b/` → `a/b`; `a/../b` → `b`. Throws on an absolute path (`/x`, `C:\x`,
 * `~/x`) or one that climbs out of the repository (`../x`): a footprint
 * outside the repo cannot be checked against another item's and would read as
 * "no overlap". Backslashes are read as separators. A bare name without a
 * slash is a named resource (`db-schema`, `CHANGELOG`) and compares by name.
 */
export function normalizeTouch(raw: string): string {
  const value = String(raw ?? '').trim().replace(/\\/g, '/');
  if (!value) throw new Error('touches entry is empty');
  if (value.startsWith('/') || value.startsWith('~') || /^[A-Za-z]:\//.test(value)) {
    throw new Error(`touches entry must be repository-relative: ${raw}`);
  }
  const out: string[] = [];
  for (const segment of value.split('/')) {
    if (segment === '' || segment === '.') continue;
    if (segment === '..') {
      if (!out.length) throw new Error(`touches entry escapes the repository: ${raw}`);
      out.pop();
      continue;
    }
    out.push(segment);
  }
  // `.` or `a/..` is the whole repository: same as declaring nothing.
  return out.length ? out.join('/') : '**';
}

/** `touches` as stored: null stays null (= everything), entries normalized and de-duplicated. */
export function normalizeTouches(raw: unknown): string[] | null {
  if (raw === null || raw === undefined) return null;
  if (!Array.isArray(raw)) throw new Error('touches must be an array of paths, globs or resource names');
  if (raw.length > 200) throw new Error('touches has more than 200 entries');
  return [...new Set(raw.map(entry => {
    if (typeof entry !== 'string') throw new Error('touches entries must be strings');
    return normalizeTouch(entry);
  }))];
}

const GLOB = /[*?[]/;

/**
 * Glob semantics, stated once: `*` and `?` match within one path segment,
 * `**` matches any number of whole segments (zero included), `[...]` is a
 * character class. A pattern covers a path when it matches the path or any of
 * its ancestors (a directory covers what is under it).
 */
export function globToRegExp(pattern: string): RegExp {
  let source = '';
  const segments = pattern.split('/');
  segments.forEach((segment, index) => {
    const last = index === segments.length - 1;
    if (segment === '**') {
      source += last ? '.*' : '(?:[^/]+/)*';
      return;
    }
    source += segment.replace(/[.+^${}()|\\]/g, '\\$&').replace(/\*/g, '[^/]*').replace(/\?/g, '[^/]');
    if (!last) source += '/';
  });
  return new RegExp(`^${source}$`);
}

function isAncestorOrSelf(ancestor: string[], path: string[]): boolean {
  return ancestor.length <= path.length && ancestor.every((segment, i) => segment === path[i]);
}

const segmentRe = (segment: string) => globToRegExp(segment);

/** The glob matches the path or one of its ancestors: a directory covers what is under it. */
function covers(pattern: string, path: string): boolean {
  const re = globToRegExp(pattern);
  const segments = path.split('/');
  for (let n = segments.length; n > 0; n--) if (re.test(segments.slice(0, n).join('/'))) return true;
  return false;
}

/** The glob may match the path itself or something below it (the path may be a directory). */
function mayMatchUnder(pattern: string, path: string): boolean {
  const glob = pattern.split('/');
  const segments = path.split('/');
  for (const [i, segment] of segments.entries()) {
    if (glob[i] === undefined) return false;
    if (glob[i] === '**') return true;
    if (!segmentRe(glob[i]).test(segment)) return false;
  }
  return true;
}

/**
 * Whether two normalized `touches` entries may name the same thing.
 *
 * - literal vs literal: one is the other or an ancestor of it.
 * - glob vs literal: the glob covers the literal (matches it or an ancestor),
 *   or may match something below it — a literal may be a directory.
 * - glob vs glob: compared segment by segment over the shorter one; a `**`
 *   on either side overlaps, two different literals do not, a glob segment
 *   against a literal one must match it, two glob segments are assumed to
 *   intersect. Conservative by design: `src/*.ts` and `src/*.md` overlap. A
 *   false overlap costs wall-clock time; a missed one costs a conflict.
 */
export function touchesOverlap(a: string, b: string): boolean {
  const globA = GLOB.test(a);
  const globB = GLOB.test(b);
  if (!globA && !globB) {
    const sa = a.split('/');
    const sb = b.split('/');
    return isAncestorOrSelf(sa, sb) || isAncestorOrSelf(sb, sa);
  }
  if (globA && globB) {
    const sa = a.split('/');
    const sb = b.split('/');
    for (let i = 0; i < Math.min(sa.length, sb.length); i++) {
      if (sa[i] === '**' || sb[i] === '**') return true;
      const ga = GLOB.test(sa[i]);
      const gb = GLOB.test(sb[i]);
      if (!ga && !gb && sa[i] !== sb[i]) return false;
      if (ga !== gb && !segmentRe(ga ? sa[i] : sb[i]).test(ga ? sb[i] : sa[i])) return false;
    }
    return true;
  }
  const [glob, literal] = globA ? [a, b] : [b, a];
  return covers(glob, literal) || mayMatchUnder(glob, literal);
}

/** Whether an item's footprint includes an always-serial resource. Null (= everything) does. */
export function touchesAlwaysSerial(touches: string[] | null): boolean {
  if (touches === null) return true;
  return touches.some(entry => entry === '**' || ALWAYS_SERIAL_TOUCHES.some(serial => touchesOverlap(entry, serial)));
}

/** `parallel` as stored: `serial` pins the item to run alone; anything else is `auto`. */
export function normalizeParallel(raw: unknown): 'auto' | 'serial' {
  if (raw === undefined || raw === null || raw === 'auto') return 'auto';
  if (raw === 'serial') return 'serial';
  throw new Error(`parallel must be 'auto' or 'serial', not ${JSON.stringify(raw)}`);
}

/**
 * Check a plan's `dependsOn` graph: every id names an item of the plan, no
 * item depends on itself, and there is no cycle (a cycle would leave every
 * item on it waiting forever). Throws with the offending ids.
 */
export function checkDependencies(items: Array<{ id: string; title?: string; dependsOn?: string[] | null }>): void {
  const ids = new Set(items.map(item => item.id));
  for (const item of items) {
    for (const dep of item.dependsOn ?? []) {
      if (dep === item.id) throw new Error(`Plan item "${item.title ?? item.id}" cannot depend on itself`);
      if (!ids.has(dep)) throw new Error(`Unknown dependsOn id ${dep} on plan item "${item.title ?? item.id}"`);
    }
  }
  const state = new Map<string, 'visiting' | 'done'>();
  const byId = new Map(items.map(item => [item.id, item]));
  const visit = (id: string, path: string[]) => {
    if (state.get(id) === 'done') return;
    if (state.get(id) === 'visiting') throw new Error(`dependsOn cycle: ${[...path, id].join(' → ')}`);
    state.set(id, 'visiting');
    for (const dep of byId.get(id)?.dependsOn ?? []) visit(dep, [...path, id]);
    state.set(id, 'done');
  };
  for (const item of items) visit(item.id, []);
}
