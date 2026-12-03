import { hasAccountAuthority, executionEnvironmentFor } from '@/security/execution-environments';
import { buildAgentContext } from '@/core/agent/context';
import { withCliKubeconfig } from '@/security/cli-kubeconfig';
import { browserRuntimeMounts, browserRuntimePaths } from '@/security/runtime-path';
/**
 * Scorer gates — deterministic verifiers a parent attaches to a `spawn_child`
 * call to check the child actually met its contract, instead of trusting the
 * child's word.
 *
 * Inspired by CodeWhale's Fleet scorers. This operationalizes house-rule #4
 * ("typed deliverable per role"): a role already declares an `expectedOutput`
 * shape; a scorer is a cheap, deterministic check that the deliverable
 * satisfies it. A failed scorer downgrades the child's status to
 * `contract_failed` (fail loud) — the parent decides what to do, rather than
 * synthesizing against an output that silently missed the brief.
 *
 * Scorers are deterministic and run AFTER the child returns `ok`, BEFORE the
 * result is surfaced to the parent. All but one are side-effect free;
 * `command_exit_zero` runs a verification command (a test suite, a build, a
 * linter) because some contracts can only be checked by executing something.
 * Its constraints are documented on the variant.
 */

import { existsSync, statSync } from 'node:fs';
import { isAbsolute, join, relative, resolve, sep } from 'node:path';
import { WorkspaceFS } from '@/security/workspace-fs';
import { detectRunner, getSandboxMode } from '@/security/shell-sandbox';
import { basename as programName, commandPolicyViolation, matchDestructiveCommand, matchElevatedCommand, tokenizeSafe } from '@/tools/shell/policy';
import { coreLogger } from '@/utils/logger';
import type { SwarmReceipt } from './receipt';

/** Which part of the child result a text scorer inspects. */
export type ScorerTarget = 'output' | 'notes';

/**
 * A single deterministic check. Provided by the parent via `spawn_child`
 * params, so the shapes are intentionally small and validated at the boundary
 * (`parseScorers`).
 */
export type Scorer =
  | { kind: 'non_empty' }
  | { kind: 'contains'; value: string; on?: ScorerTarget }
  | { kind: 'regex'; pattern: string; flags?: string; on?: ScorerTarget }
  | { kind: 'json'; requiredKeys?: string[]; object?: boolean }
  | { kind: 'file_exists'; path: string }
  /**
   * Check the child's DETERMINISTIC RECEIPT rather than anything it said.
   * Every other scorer inspects text the child authored; this one inspects
   * counters the ToolExecutor observed, so "claims success but wrote no files"
   * is caught without parsing prose.
   */
  | {
      kind: 'side_effect';
      minFilesChanged?: number;
      minCommandsRun?: number;
      maxToolErrors?: number;
      /**
       * Fail a child that attempted tools and had EVERY attempt error out.
       * Not the same as `maxToolErrors`: a child with 20 successes and 5
       * errors worked fine, while one with 0 successes and 1 error had no
       * working tools at all and answered from memory. Applied to every
       * spawn (see `deriveToolOutageScorer`), because an answer produced
       * during a total tool outage is unverified no matter how it reads.
       */
      requireWorkingTools?: boolean;
    }
  /**
   * Run a command in the child's workspace and pass on exit 0.
   *
   * The only scorer that produces NEW evidence rather than inspecting evidence
   * already collected — this is what lets "done" mean "the suite passes"
   * instead of "the child says the suite passes". It is the roadmap's
   * `pre_verify` (ROADMAP.md, "Completion contracts") in scorer form.
   *
   * Deliberately constrained, because the command comes from a parent LLM
   * whose context can include untrusted tool and web output:
   *
   * - **Only for a child that already holds the shell tool.** A gate must not
   *   be a way to run commands as a role the operator kept away from them, so
   *   a `research` or `writing` child fails this scorer instead of executing
   *   it (`ScorerContext.canRunCommands`).
   * - **The operator's permission decision**, taken through `routeApproval` —
   *   the same decision `tool-executor` and `base-tool` share — because holding
   *   a tool is not the same as being allowed to use it and a third reading of
   *   the stored level would drift from the other two. A stored DENY refuses;
   *   ASK auto-approves exactly as it does for the child's own shell tool.
   * - **The shell tool's own content policy**, shared from `tools/shell/policy`
   *   rather than copied: the same denylist and injection patterns, plus an
   *   outright refusal of anything `ELEVATED_COMMANDS` matches. A verification
   *   command never needs `sudo`, and the elevated path is DENY-by-default for
   *   the tool precisely because nothing should reach it unreviewed.
   * - **SAFE mode**, so `tokenizeSafe` rejects every shell metacharacter (`;`,
   *   `&`, `|`, redirects, `$()`, backticks, newlines, brace expansion). A
   *   verification command is an argv; anything needing a pipeline is not one.
   *   A shell interpreter as the head is refused for the same reason: safe mode
   *   cannot see inside the string `sh -c` is handed, so the guarantee would
   *   stop at the quote.
   * - `cwd` resolved through `WorkspaceFS`, the resolver `file_exists` uses, so
   *   it cannot reach outside the child's workspace.
   * - Hard timeout; a check that hangs is a failed check, not a hung run.
   *
   * What it does NOT get, stated because the opposite is easy to assume: the
   * process sandbox is `security.shellSandbox`, which defaults to `'off'`. When
   * it is off this runs unwrapped and unisolated, exactly like the shell tool.
   * It does not go through the tool's ASK-level `execute` permission either —
   * the capability gate above is what stands in for that, and it is a coarser
   * instrument.
   */
  | { kind: 'command_exit_zero'; command: string; timeoutMs?: number }
  /**
   * Passes when ANY of its members passes. The one gate that can be stated
   * without knowing how the child will work.
   *
   * A single `command_exit_zero` asserts both that the work is right and that
   * one exact command proves it. The second half is a guess about a child that
   * has not run yet — which runner it reaches for, what it names its tests,
   * whether it ships a suite at all — and when the guess is wrong the child is
   * marked `contract_failed` for work that was correct. That is not a
   * hypothetical: a build that passed every one of its acceptance tests was
   * re-dispatched twice because the verification command named a path the gate
   * could not spawn.
   *
   * So: state the alternatives.
   *
   *     {"kind":"any_of","scorers":[
   *       {"kind":"command_exit_zero","command":"pytest -q"},
   *       {"kind":"command_exit_zero","command":"python3 -m unittest discover"}]}
   *
   * Members are evaluated in order and evaluation stops at the first pass, so
   * put the cheapest first. Nesting is one level deep by design — a tree of
   * alternatives is a program, and a gate is a check.
   */
  | { kind: 'any_of'; scorers: Scorer[] };

export interface ScorerFailure {
  /** Human-readable scorer label, e.g. `regex(/PASS/)` or `file_exists`. */
  scorer: string;
  /** Why it failed — surfaced to the parent so the miss is unambiguous. */
  reason: string;
  /**
   * Whether re-running the child could plausibly fix this. Defaults to true —
   * an ordinary missed check is exactly what the contract retry is for.
   *
   * `false` marks a failure the child has no power over: it holds no shell
   * tool, the operator denied the permission, the command is denylisted, the
   * workspace is missing. Re-dispatching on one of those buys a second
   * identical failure at the price of a full child run, so the retry loop
   * skips it and the parent sees the refusal once.
   */
  retryable?: boolean;
}

export interface ScorerOutcome {
  passed: boolean;
  /** Number of scorers actually evaluated. */
  ran: number;
  /** Empty when `passed` is true. */
  failures: ScorerFailure[];
  /**
   * Set when the gate could not be evaluated at all (today: the run was
   * cancelled). `passed` is true in that case because nothing judged the work —
   * absence of a verdict, not a favourable one.
   */
  notEvaluated?: string;
}

/**
 * Render a failed gate as a corrective instruction for a re-dispatch.
 *
 * This is what makes a contract retry a LOOP rather than a re-roll: the second
 * attempt is told precisely which checks failed and why, so it corrects rather
 * than re-sampling the same mistake. Pure and separately testable, because the
 * spawner that calls it cannot be exercised without booting an agent.
 *
 * Returns null when there is nothing actionable to say — an empty failure list
 * means the caller should not be retrying at all, and a retry prompt that names
 * no defect is worse than none: it asks the child to guess what went wrong.
 */
export function renderContractFeedback(
  failures: ScorerFailure[],
  attempt: number,
  maxAttempts: number,
): string | null {
  if (failures.length === 0) return null;
  const lines = failures.map((f) => `- ${f.scorer}: ${f.reason}`).join('\n');
  // `attempt` is the retry index (1 = first retry), so the run being briefed is
  // `attempt + 1` of `maxAttempts + 1`. Telling the final run it is "attempt 1
  // of 2" in the same breath as rejecting its predecessor is a contradiction
  // the model has to resolve.
  return (
    `PREVIOUS ATTEMPT REJECTED. This is attempt ${attempt + 1} of ${maxAttempts + 1}.\n` +
    `Your last answer was produced but FAILED these deterministic checks:\n${lines}\n\n` +
    `Redo the task so every check above passes. The checks are mechanical and ` +
    `will run again on this attempt — they inspect what you actually produced ` +
    `(and, where they read the execution record, what you actually did), not ` +
    `how you describe it. Fix the specific defect named; do not restate the ` +
    `previous answer with different wording.`
  );
}

/**
 * Delegation/meta tools. They move work rather than produce evidence, so they
 * do not count as "a tool that worked" for the outage gate.
 */
const META_TOOLS = new Set(['spawn_child', 'collect_children', 'escalate_to_other_lane']);

/**
 * Shells, which take a command STRING rather than arguments. Refused as the
 * head of a `command_exit_zero` check: safe-mode tokenization cannot see inside
 * the string they are handed, so every guarantee the check rests on stops at
 * the quote.
 */
const SHELL_INTERPRETERS = new Set(['sh', 'bash', 'zsh', 'ksh', 'dash', 'ash', 'fish', 'csh', 'tcsh']);

/**
 * Flags that hand a shell a command string.
 *
 * `-s` (read the script from stdin) is deliberately absent: a scorer command
 * has no stdin to speak of, and including it refused `pytest packages/dash -s`
 * — the `dash` directory followed by pytest's own flag.
 *
 * The residual cost, stated: a command whose argument happens to be a shell
 * name followed later by `-c` — `pytest -k fish -c pytest.ini` — is refused.
 * That is contrived where the prefixes this catches are not.
 */
const SHELL_STRING_FLAGS = new Set(['-c', '--command']);

/** Flags whose VALUE is executed as a command line: `env -S "sh -c id"`. */
const RUNS_A_COMMAND_STRING = new Set(['-S', '--split-string', '-c', '--command']);

/** A combined short-flag cluster carrying `c`: `sh -xc "…"` is `sh -x -c "…"`. */
const SHORT_CLUSTER_WITH_C = /^-[a-z]*c[a-z]*$/;

/**
 * The shell a command hands a command string to, or null.
 *
 * Read from the argv the command TOKENIZES to — the form that is actually
 * spawned — so a wrapper or a quote cannot hide it: `env sh -c …`,
 * `timeout 60 sh -c …`, `xargs sh -c …`, `/usr/bin/env bash -c …` and
 * `"sh" -c …` all resolve to the same three tokens.
 *
 * A shell NAMED elsewhere is not the target: `pytest -k sh` mentions one and
 * runs nothing. The pairing with `-c`/`-s` is what makes it an interpreter
 * invocation, and a shell as the head with no such flag (`sh script.sh`) is
 * caught too, since that is still a shell reading a file we cannot inspect.
 */
/**
 * Shell BUILTINS, which are not executables. `cd` is the one that matters:
 * a model writing a verification command reaches for `cd <dir> && <test>`
 * by reflex, and `cd /path` tokenizes cleanly — no metacharacter for
 * `tokenizeSafe` to catch — so it passes every other check and then fails to
 * spawn, because there is no `cd` binary to run.
 */
const SHELL_BUILTINS: ReadonlySet<string> = new Set([
  'cd', 'export', 'source', '.', 'eval', 'exec', 'alias', 'unset', 'set',
  'shift', 'trap', 'ulimit', 'umask', 'wait', 'jobs', 'fg', 'bg',
]);

/**
 * Why this command can never pass the gate, or null when its shape is fine.
 * Phrased for the model that wrote it: every branch says what to write instead.
 */
export function commandScorerShapeError(command: string): string | null {
  const shellArg = namesShellWithCommandString(command);
  if (shellArg) {
    return (
      `runs a shell with a command string (${shellArg}), which defeats the argv-only guarantee. ` +
      `Give the command directly, e.g. "npm test" or "python3 -m unittest discover".`
    );
  }
  const argv = tokenizeSafe(command);
  if (!argv) {
    return (
      'contains shell syntax (&&, ||, |, ;, <, >, $(), backticks, braces or a newline) and is run ' +
      'as argv with no shell, so it cannot be parsed. Give ONE command — "npm test", ' +
      '"python3 -m unittest discover" — and let the child\'s own working directory apply ' +
      'instead of prefixing a `cd`.'
    );
  }
  const head = programName(argv[0] ?? '');
  if (SHELL_BUILTINS.has(head)) {
    return (
      `starts with the shell builtin "${head}", which is not an executable and cannot be spawned. ` +
      `Drop it and give the command itself — the child already runs in its own workspace.`
    );
  }
  return null;
}

function namesShellWithCommandString(command: string): string | null {
  const argv = tokenizeSafe(command) ?? command.trim().split(/\s+/);
  const nameOf = programName;

  for (let i = 0; i < argv.length; i++) {
    const token = argv[i];

    // A token that is itself a command LINE, but ONLY as the value of a flag
    // that runs one — `env -S "sh -c id"` hands the whole string to env, which
    // splits it and executes the shell inside. Checked on every token it
    // refused `npm test -- -t "bash script handling"` and `pytest -k "sh or
    // bash"`, non-retryably, over an ordinary test filter.
    const prevToken = argv[i - 1];
    if (prevToken && RUNS_A_COMMAND_STRING.has(prevToken)) {
      const inner = token.trim().split(/\s+/);
      if (inner.length > 1 && SHELL_INTERPRETERS.has(nameOf(inner[0]))) return nameOf(inner[0]);
    }

    const name = nameOf(token);
    if (!SHELL_INTERPRETERS.has(name)) continue;

    // At the head: an invocation whatever follows. `sh script.sh` reads a file
    // safe mode cannot inspect.
    if (i === 0) return name;

    // A command-string flag after it, anywhere — including a combined short
    // cluster, since `sh -xc "…"` is `sh -x -c "…"`. Not resolved by peeling
    // known wrappers: that was tried twice and an unmodelled prefix
    // (`taskset`, `firejail`, `systemd-run`) walked through both times.
    for (let j = i + 1; j < argv.length; j++) {
      if (SHELL_STRING_FLAGS.has(argv[j]) || SHORT_CLUSTER_WITH_C.test(argv[j])) return name;
    }

    // A BARE shell name that is not some flag's value is being invoked, even
    // with no `-c`: `env sh script.sh`. The two exclusions are what keep
    // ordinary commands out — `pytest packages/dash -s` names a PATH, and
    // `pytest -k sh` / `pytest -k fish` pass one as a flag's value.
    const prev = argv[i - 1];
    const isFlagValue = !!prev && /^-{1,2}[a-z][a-z0-9-]*$/i.test(prev);
    if (!/[\\/]/.test(token) && !isFlagValue) return name;
  }
  return null;
}

/** Cap on the text a `contains` scorer scans — bounds pathological input. */
const MAX_SCAN_CHARS = 100_000;

/**
 * Tighter cap for `regex`: a backtracking match is super-linear, so we keep
 * the scanned text small in addition to the pattern guards in `parseScorers`.
 */
const MAX_REGEX_SCAN_CHARS = 10_000;

/** Upper bound on a scorer regex pattern length (parsed from LLM args). */
export const MAX_REGEX_PATTERN_LEN = 200;

/**
 * Ceiling on the whole gate, across every scorer attached to one spawn. The
 * per-scorer clamp bounds one check; this bounds the set, which is what the
 * caller actually waits on.
 */
export const MAX_SCORER_GATE_MS = 900_000;

/** Default deadline for a `command_exit_zero` check. */
export const DEFAULT_COMMAND_SCORER_TIMEOUT_MS = 120_000;

/** Ceiling on it. A gate is a check, not the run. */
export const MAX_COMMAND_SCORER_TIMEOUT_MS = 600_000;

/** Least time worth starting a command check with. Below it, nothing can pass. */
export const MIN_COMMAND_SCORER_TIMEOUT_MS = 1_000;

/** Upper bound on a verification command's length (parsed from LLM args). */
export const MAX_COMMAND_SCORER_LEN = 500;

/** How much of a failing command's output is quoted back in the failure. */
const MAX_COMMAND_OUTPUT_CHARS = 2_000;

/**
 * Quote a failing command's output into the failure reason, keeping the END.
 *
 * The reason text is what the contract retry puts in front of the next attempt,
 * so which 2k is kept decides whether the retry can act. A test runner's or
 * compiler's first 2k is banner, config and passing cases; the failure, the
 * stack and the summary are all at the tail. `stderr` leads because a build that
 * writes both put the diagnosis there.
 */
export function formatCommandOutput(stdout: string, stderr: string): string {
  const err = (stderr ?? '').trim();
  const out = (stdout ?? '').trim();
  if (!err && !out) return ' with no output';

  // Budgeted separately, not concatenated then truncated — and NEITHER stream
  // may take the whole budget while the other is non-empty. Joining first and
  // keeping the last 2k drops stderr whenever stdout is larger; giving stderr
  // the full budget first drops stdout whenever stderr is larger. A failing
  // `npm test` puts the npm ERR! boilerplate on stderr and the assertion diff
  // on stdout, so either extreme hands the retry the half that says nothing.
  const share = err && out ? Math.floor(MAX_COMMAND_OUTPUT_CHARS / 2) : MAX_COMMAND_OUTPUT_CHARS;
  const errKept = tail(err, err ? share : 0);
  // Whatever stderr did not use goes to stdout, so a short stderr still leaves
  // the full remainder for the diff.
  const outKept = tail(out, out ? MAX_COMMAND_OUTPUT_CHARS - errKept.text.length : 0);

  const parts = [errKept, outKept].filter((p) => p.text.length > 0);
  if (parts.length === 0) return ' with no output';
  const omitted = errKept.omitted + outKept.omitted;
  const body = parts.map((p) => p.text).join('\n');
  return omitted > 0 ? `:\n…(${omitted} earlier chars omitted)\n${body}` : `:\n${body}`;
}

/** The last `budget` characters of `text`, and how many were dropped. */
function tail(text: string, budget: number): { text: string; omitted: number } {
  if (budget <= 0) return { text: '', omitted: text.length };
  if (text.length <= budget) return { text, omitted: 0 };
  return { text: text.slice(-budget), omitted: text.length - budget };
}

/**
 * Reject regex patterns prone to catastrophic backtracking (ReDoS). The
 * scorer pattern comes from the parent LLM, whose context can include
 * untrusted tool/web output — a malicious pattern like `(a+)+$` could hang
 * the single-threaded runtime. This is a conservative heuristic, not a proof:
 * it flags a quantifier applied to a group that itself ends in a quantifier
 * (nested quantifiers), which covers the classic exponential cases. JS has no
 * built-in linear-time regex engine, so we pair this with `MAX_REGEX_SCAN_CHARS`
 * and `MAX_REGEX_PATTERN_LEN` rather than executing arbitrary patterns freely.
 */
export function looksCatastrophic(pattern: string): boolean {
  // A group `(...)` whose last in-group token is a quantifier, immediately
  // followed by another quantifier: (…+)+ (…*)+ (…+)* (…{n,})? etc.
  return /\([^)]*[+*}]\)\s*[+*{]/.test(pattern);
}

/** The shape of the result a scorer inspects (subset of ChildResult). */
export interface ScorableResult {
  output: unknown;
  notes?: string;
  /** Framework-built side-effect audit; the only non-self-reported evidence. */
  receipt?: SwarmReceipt;
}

/** Context a scorer may need: the user scope for file checks, plus any
 *  filesystem evidence the spawner measured around the child's run. */
export interface ScorerContext {
  userId?: string;
  /**
   * The child's workspace root (`WorkspaceFS.forAgent` of the spawning
   * context): where `file_exists` looks and `command_exit_zero` runs when
   * there is no dev-mode project. Absent means there is no workspace, and
   * those checks refuse rather than fall back to a shared root.
   */
  workspaceRoot?: string;
  /**
   * Whether the child holds the shell tool. Gates `command_exit_zero`: a scorer
   * that ran commands for a role without shell access would be a way around the
   * role's toolset rather than a check on its output. Absent (`undefined`) reads
   * as NOT allowed — a gate whose authority cannot be established must not run.
   */
  canRunCommands?: boolean;
  /** The child's role, for the permission decision. */
  role?: string;
  /**
   * The child's session, workspace and space, for the space role cap and I6
   * (`routeApprovalFor`). The workspace is passed on its own so a space
   * workspace that arrives without its space scope is refused, not run as
   * personal.
   */
  sessionId?: string;
  workspaceId?: string | null;
  space?: import('@/core/types').AgentSpace | null;
  /** The pipeline stage opted into host network + Docker socket (`hostServices`). */
  hostServices?: boolean;
  executionEnvironmentId?: string;
  /** What started the run: a `listen` turn's gate commands are refused like its writes (§9.3). */
  trigger?: import('@/core/types').AgentTrigger;
  /** Members of other installs read the run (federation §7.5): its gate commands follow the federated rules. */
  audienceFederated?: boolean;
  /**
   * The dev-mode project directory the child's own tools operated in, when the
   * session has one. Absent for an ordinary session, where the workspace root
   * IS the child's working directory.
   *
   * Without this the gate checked a different tree from the one the child
   * changed: `worker-spawner` sets `context.metadata.projectPath` on a dev-mode
   * child (worker-spawner.ts), so its `shell__run` executes in the project,
   * while the scorer resolved the per-user workspace root and ran
   * `python3 -m unittest discover` somewhere with no tests in it. The gate
   * failed, the child was marked `contract_failed`, and the parent spawned
   * another — six of them on one measured turn, 460k tokens, for work that was
   * already correct.
   *
   * It also explains a behaviour that looked like the model being careless: it
   * kept writing `cd <project> && <test>`, which the argv-only gate refuses.
   * That was the model compensating for this, correctly.
   */
  projectPath?: string;
  /** Shared wall-clock deadline for the whole gate; set by `runScorers`. */
  deadline?: number;
  /**
   * The run's cancellation signal. Threaded so a `command_exit_zero` check dies
   * with the session instead of outliving it: a cancelled parent otherwise
   * leaves scorer commands running with the awaited spawn unresolved.
   */
  signal?: AbortSignal;
  /**
   * Files that actually differ in the workspace across the child's run, from
   * `workspace-snapshot.ts`. `null` = not measured (no file-aware scorer asked
   * for it, or the workspace could not be walked) — never "nothing changed".
   *
   * Exists because `filesChanged` counts only file-mutating TOOL calls, so a
   * child that writes through `shell__run` reads as having changed nothing.
   */
  filesTouched?: number | null;
  /**
   * Run the command in this folder instead of the context's own. Only for a
   * caller that has already checked it lies at or below that folder
   * (`evidence-hooks.ts`): moving the directory through `projectPath` instead
   * would also change which execution environment the context selects.
   */
  cwd?: string;
  /** `OCTIPUS_LANE_ID`/`OCTIPUS_LANE_WORKTREE` when the command runs for a pipeline lane (`laneEnv`). */
  laneEnv?: Record<string, string>;
  /**
   * Handed the raw result of every `command_exit_zero` command that actually
   * ran, pass or fail. The gate itself only says pass or why it failed; a
   * caller that records the run as evidence (`evidence-hooks.ts`) needs the
   * exit code, the timeout flag and the output of a PASSING run too, and
   * reading them here keeps it on this one execution path instead of a second
   * runner beside it. Not called for a command that was refused or never
   * started.
   */
  onCommandResult?: (result: { exitCode: number | null; timedOut: boolean; signal?: string | null; stdout: string; stderr: string }) => void;
}

/**
 * The child's workspace as the filesystem tool sees it (same extras), or
 * null when the context names none. The scorer is a check the system runs
 * over a root the spawner resolved, hence the explicit system-job form.
 */
function scorerAgentContext(ctx: ScorerContext) {
  return buildAgentContext({ id: `scorer-${ctx.sessionId ?? 'gate'}`, userId: ctx.userId ?? '', sessionId: ctx.sessionId ?? '',
    role: ctx.role ?? 'general', topic: 'general', model: 'scorer', status: 'running', attended: false,
    scope: { workspaceId: ctx.workspaceId ?? null, space: ctx.space ?? null, trigger: ctx.trigger ?? 'user', funding: 'own' },
    metadata: { ...(ctx.executionEnvironmentId ? { executionEnvironmentId: ctx.executionEnvironmentId } : {}), ...(ctx.projectPath ? { projectPath: ctx.projectPath } : {}), hostServices: ctx.hostServices } });
}

/** Same permission, flow label and environment policy as the child's shell tool. */
async function authorizeScorerCommand(ctx: ScorerContext, command: string) {
  const [{ getPermissionManager }, { routeApprovalFor }, { applyFlowGuard, loadFlowLabel }, { getConfig }] = await Promise.all([
    import('@/security/permissions'), import('@/security/approval-route'), import('@/security/flow-guard'), import('@/config'),
  ]);
  const context = scorerAgentContext(ctx);
  const action = matchElevatedCommand(command) ? 'execute_elevated' : matchDestructiveCommand(command) ? 'execute_destructive' : 'execute';
  const call = { toolId: 'shell', action, toolName: 'run', args: { command } };
  await loadFlowLabel(ctx.sessionId);
  const permission = await getPermissionManager().check(ctx.userId!, 'shell', action, call.args, context, { revalidate: true });
  const guarded = applyFlowGuard(getConfig().agent.flowGuard, ctx.sessionId, call, permission);
  return routeApprovalFor(context, call, guarded, { unattendedDenyActions: getConfig().multiuser?.unattendedDenyActions });
}

function scorerWorkspace(ctx: ScorerContext): WorkspaceFS | null {
  return ctx.workspaceRoot ? WorkspaceFS.forAgent({ system: true, root: ctx.workspaceRoot }) : null;
}

/** Explicit working-directory switches, not test inputs that the child may create. */
function commandDirectories(command: string, cwd: string): string[] {
  const argv = tokenizeSafe(requoteSplitPath(command, cwd));
  if (!argv) return [];
  const head = programName(argv[0]);
  const flags = head === 'pnpm' ? ['-C', '--dir']
    : head === 'npm' ? ['--prefix']
    : head === 'yarn' ? ['--cwd']
    : head === 'git' ? ['-C']
    : head === 'make' ? ['-C', '--directory'] : [];
  const paths: string[] = [];
  let base = cwd;
  for (let i = 1; i < argv.length && argv[i] !== '--'; i++) {
    const flag = flags.find((f) => argv[i] === f || argv[i].startsWith(`${f}=`) || (f === '-C' && argv[i].startsWith(f)));
    if (!flag) continue;
    const value = argv[i] === flag ? argv[++i]
      : argv[i].startsWith(`${flag}=`) ? argv[i].slice(flag.length + 1) : argv[i].slice(flag.length);
    if (!value) continue;
    const directory = resolve(base, value);
    paths.push(directory);
    // git/make apply successive -C switches relative to the previous one.
    if (head === 'git' || head === 'make') base = directory;
  }
  return paths;
}

/**
 * Probe directory visibility using the SAME sandbox as the verification command.
 * Never mount a path just because the parent put it in argv. Before spawning,
 * paths inside the child's tree may still be created by the requested work.
 */
export async function scorerEnvironmentError(
  scorers: Scorer[], cwd: string, options: { beforeSpawn?: boolean; signal?: AbortSignal; deadline?: number } = {},
): Promise<string | null> {
  const deadline = options.deadline ?? Date.now() + 10_000;
  for (const scorer of scorers) {
    if (scorer.kind === 'any_of') {
      const errors: string[] = [];
      for (const member of scorer.scorers) {
        const error = await scorerEnvironmentError([member], cwd, { ...options, deadline });
        if (!error) break;
        errors.push(error);
      }
      if (errors.length === scorer.scorers.length) return errors.join('; ');
      continue;
    }
    if (scorer.kind !== 'command_exit_zero') continue;
    const directories = commandDirectories(scorer.command, cwd);
    if (!directories.length) continue;
    const { LocalShellOperations } = await import('@/tools/shell/local-operations');
    for (const directory of directories) {
      const rel = relative(cwd, directory);
      if (options.beforeSpawn && rel !== '..' && !rel.startsWith(`..${sep}`) && !isAbsolute(rel)) continue;
      // Single-quoted fragments also work with tokenizeSafe (no shell is used).
      const quoted = "'" + directory.replace(/'/g, "'\"'\"'") + "'";
      const remaining = deadline - Date.now();
      if (remaining <= 0) return 'Scorer environment: directory visibility checks exceeded their deadline';
      try {
        const mode = getSandboxMode();
        const unwrapped = mode === 'off' || (mode === 'auto' && !detectRunner());
        // Without a process sandbox the host filesystem IS the execution view.
        // This also avoids depending on a Unix `test` executable on Windows.
        const result = unwrapped
          ? { exitCode: statSync(directory).isDirectory() ? 0 : 1, stdout: '', stderr: '' }
          : await new LocalShellOperations().exec(`test -d ${quoted}`, cwd, {
              timeout: Math.min(5_000, remaining), signal: options.signal,
            });
        if (result.exitCode === 0) continue;
        return `Scorer environment: directory "${directory}" is unavailable from the child's execution directory "${cwd}" ` +
          `(sandbox visibility check failed${formatCommandOutput(result.stdout, result.stderr)}). ` +
          'Select the repository as the session project and use a command relative to it; the child was not asked to repair this environment.';
      } catch (error) {
        return `Scorer environment: could not check directory "${directory}" from "${cwd}": ${error instanceof Error ? error.message : String(error)}`;
      }
    }
  }
  return null;
}

/**
 * Coerce the targeted field to text, JSON-stringifying non-strings.
 * `null`/`undefined` become the empty string — NOT the literal `"\"\""` —
 * so a `non_empty` gate correctly fails an absent deliverable instead of
 * passing on the JSON encoding of emptiness.
 */
function asText(result: ScorableResult, on: ScorerTarget): string {
  const v = on === 'notes' ? result.notes : result.output;
  let s: string;
  if (typeof v === 'string') s = v;
  else if (v === null || v === undefined) s = '';
  else s = JSON.stringify(v);
  return s.length > MAX_SCAN_CHARS ? s.slice(0, MAX_SCAN_CHARS) : s;
}

/**
 * Run every scorer against a child result. Returns the aggregate outcome —
 * `passed` is true only when ALL scorers pass. A scorer that throws unexpectedly
 * is recorded as a failure (fail loud) rather than skipped.
 */
export async function runScorers(
  scorers: Scorer[],
  result: ScorableResult,
  ctx: ScorerContext,
): Promise<ScorerOutcome> {
  const failures: ScorerFailure[] = [];
  // One deadline for the whole gate, not one per scorer. `parseScorers` allows
  // 20 scorers and each `command_exit_zero` may ask for up to 600s, and they
  // run sequentially AFTER the worker returned — outside the child's
  // `wallClockMs`, which only bounds the spawn. Without this a single spawn
  // could sit in its gates for hours.
  // A caller-supplied deadline wins: the spawn path leaves it unset and gets
  // the default budget, while anything already operating under a tighter one
  // (a test, or a future caller with its own clock) is honoured rather than
  // silently widened.
  const deadline = ctx.deadline ?? Date.now() + MAX_SCORER_GATE_MS;
  let ran = 0;

  for (const scorer of scorers) {
    if (Date.now() >= deadline) {
      failures.push({
        scorer: scorer.kind,
        // Retryable for the same reason as the per-check floor: the next
        // attempt starts a fresh gate budget.
        reason: `the verification gate exceeded its overall ${MAX_SCORER_GATE_MS}ms budget before this check ran`,
      });
      break;
    }
    ran++;
    try {
      const failure = await evaluate(scorer, result, { ...ctx, deadline });
      if (failure) failures.push(failure);
    } catch (err) {
      // A gate that could not be EVALUATED is different from one that failed:
      // a cancelled run says nothing about the work, so the whole outcome is
      // reported as not-run rather than as the child missing its contract.
      if (err instanceof ScorerNotEvaluated) {
        coreLogger.info({ scorer: scorer.kind, reason: err.message }, 'Scorer gate not evaluated');
        // Failures already recorded are real verdicts and stand. Only THIS
        // check went unjudged, so the cancellation cannot launder a
        // `file_exists` miss an earlier scorer had already found.
        return {
          passed: failures.length === 0,
          ran: ran - 1,
          failures,
          notEvaluated: err.message,
        };
      }
      // Otherwise: a scorer should never throw, and if it does, treat it as a
      // failed gate so a broken check can't masquerade as a pass.
      coreLogger.error({ err, scorer: scorer.kind }, 'Scorer threw — counting as failure');
      failures.push({ scorer: scorer.kind, reason: `scorer error: ${(err as Error).message}` });
    }
  }

  return { passed: failures.length === 0, ran, failures };
}

/**
 * Raised when a gate could not be evaluated at all — as opposed to evaluated
 * and failed. The only case today is a cancelled run: blaming the child for the
 * operator stopping the session would flip an `ok` result to `contract_failed`,
 * rewrite its receipt and persist a node row saying it missed a contract it
 * never got to be judged against.
 */
export class ScorerNotEvaluated extends Error {}

/**
 * Re-quote a verification command whose PATH was split into argv by a space.
 *
 * The gate runs argv-only, deliberately: no shell, so no injection. The model
 * therefore cannot write `cd X && pytest`, and when it needs to name a file it
 * writes the path out in full. If the workspace sits under a directory with a
 * space in its name, an unquoted absolute path becomes two arguments and the
 * interpreter is handed the first half:
 *
 *     python3 /home/me/Github Rep/proj/test_x.py
 *     → argv ['python3', '/home/me/Github', 'Rep/proj/test_x.py']
 *     → can't find '__main__' module in '/home/me/Github'
 *
 * That is a defective CHECK, not failed work, and it cost a correct build two
 * re-dispatches before this existed. The repair is deliberately narrow: a run
 * of tokens is rejoined only when the run names something that actually exists
 * and its first token alone does not. It cannot introduce a metacharacter —
 * `tokenizeSafe` has already refused every one — and it cannot reach outside
 * the workspace, because the caller resolved `cwd` through `WorkspaceFS`.
 *
 * Left alone: a command the author quoted (they have said what they meant), and
 * one where no rejoining names a real path. The residual, stated: two separate
 * arguments whose concatenation happens to be an existing path would be merged.
 */
export function requoteSplitPath(command: string, cwd: string): string {
  if (/['"]/.test(command)) return command;
  const argv = tokenizeSafe(command);
  if (!argv || argv.length < 3) return command;

  const real = (p: string): boolean => existsSync(isAbsolute(p) ? p : join(cwd, p));

  for (let start = 1; start < argv.length - 1; start++) {
    // Only a token that looks like a path and is NOT one is worth repairing.
    // `sep` as well as `/`: a Windows absolute path is `C:\…`, so testing for
    // a forward slash alone meant the repair never fired on the platform whose
    // default checkout directory — `C:\Users\<name>\…` under a folder with a
    // space — is the very case this exists for.
    if (!(argv[start].includes('/') || argv[start].includes(sep)) || real(argv[start])) continue;
    for (let end = argv.length; end > start + 1; end--) {
      const joined = argv.slice(start, end).join(' ');
      if (joined.includes("'") || !real(joined)) continue;
      return [...argv.slice(0, start), `'${joined}'`, ...argv.slice(end)].join(' ');
    }
  }
  return command;
}

/** Evaluate one scorer. Returns a failure, or null when it passes. */
async function evaluate(
  scorer: Scorer,
  result: ScorableResult,
  ctx: ScorerContext,
): Promise<ScorerFailure | null> {
  switch (scorer.kind) {
    case 'any_of': {
      // First pass wins and the rest are not run — members are alternatives,
      // not a checklist, and the cheap one is meant to go first.
      const misses: ScorerFailure[] = [];
      for (const member of scorer.scorers) {
        const failure = await evaluate(member, result, ctx);
        if (!failure) return null;
        misses.push(failure);
      }
      return {
        scorer: `any_of(${scorer.scorers.map((m) => m.kind).join(', ')})`,
        // Every alternative, not just the last: the retry brief has to say what
        // ALL the accepted routes to "done" were, or the child cannot tell
        // which one it was closest to satisfying.
        reason:
          `none of the ${misses.length} alternatives passed — ` +
          misses.map((m) => `${m.scorer}: ${m.reason}`).join('; '),
        // Retryable only if some route back is: a set of alternatives the child
        // has no power over is still a set it has no power over.
        retryable: misses.some((m) => m.retryable !== false),
      };
    }
    case 'non_empty': {
      const text = asText(result, 'output').trim();
      return text.length > 0 ? null : { scorer: 'non_empty', reason: 'output is empty' };
    }

    case 'contains': {
      const on = scorer.on ?? 'output';
      const text = asText(result, on);
      return text.includes(scorer.value)
        ? null
        : { scorer: `contains(${on})`, reason: `${on} does not contain "${truncate(scorer.value)}"` };
    }

    case 'regex': {
      const on = scorer.on ?? 'output';
      let re: RegExp;
      try {
        re = new RegExp(scorer.pattern, scorer.flags);
      } catch (err) {
        return { scorer: `regex(${truncate(scorer.pattern)})`, reason: `invalid regex: ${(err as Error).message}` };
      }
      // Tighter scan bound than other scorers — backtracking is super-linear.
      const text = asText(result, on).slice(0, MAX_REGEX_SCAN_CHARS);
      return re.test(text)
        ? null
        : { scorer: `regex(${truncate(scorer.pattern)})`, reason: `${on} does not match /${truncate(scorer.pattern)}/${scorer.flags ?? ''}` };
    }

    case 'json': {
      const raw = result.output;
      let obj: unknown;
      if (typeof raw === 'string') {
        try {
          // Tolerate a ```json / ``` code fence — weak models routinely wrap
          // JSON in one despite instructions, and the JSON inside is still
          // conforming (matches parseQAResult's fence tolerance).
          obj = JSON.parse(stripJsonFence(raw));
        } catch {
          return { scorer: 'json', reason: 'output is not valid JSON' };
        }
      } else {
        obj = raw;
      }
      const isObject = obj !== null && typeof obj === 'object' && !Array.isArray(obj);
      // `object: true` enforces object-ness even with no requiredKeys — a
      // schema of `{ type: 'object' }` must reject bare `42`/`null`/an array.
      if (scorer.object && !isObject) {
        return { scorer: 'json', reason: 'output is not a JSON object' };
      }
      if (scorer.requiredKeys && scorer.requiredKeys.length > 0) {
        if (!isObject) {
          return { scorer: 'json', reason: 'output is not a JSON object, so required keys cannot be present' };
        }
        const present = new Set(Object.keys(obj as Record<string, unknown>));
        const missing = scorer.requiredKeys.filter((k) => !present.has(k));
        if (missing.length > 0) {
          return { scorer: 'json', reason: `missing required keys: ${missing.join(', ')}` };
        }
      }
      return null;
    }

    case 'file_exists': {
      const context = scorerAgentContext(ctx);
      if (executionEnvironmentFor(context)?.backend === 'ssh') {
        try { await (await import('@/tools/filesystem/environment-operations')).remoteFilesystemOperation('file_info', { path: scorer.path }, context); return null; }
        catch (error) { return { scorer: 'file_exists', reason: `Remote file could not be verified: ${error instanceof Error ? error.message : String(error)}`, retryable: false }; }
      }
      // Resolve through the child's workspace sandbox — the same resolver the
      // filesystem tool uses — so the check respects per-user roots and path
      // relocation instead of guessing at an absolute path.
      // A dev-mode child works in its project, not the sandbox (see
      // `ScorerContext.projectPath`), so a relative path is its project's.
      const fs = ctx.projectPath && existsSync(ctx.projectPath)
        ? WorkspaceFS.withRoot(ctx.projectPath)
        : scorerWorkspace(ctx);
      if (!fs) {
        return { scorer: 'file_exists', reason: 'the child has no workspace to look in', retryable: false };
      }
      const resolved = fs.resolveOptional(scorer.path);
      if (!resolved) {
        return { scorer: 'file_exists', reason: `path "${truncate(scorer.path)}" is outside the workspace` };
      }
      return existsSync(resolved)
        ? null
        : { scorer: 'file_exists', reason: `file "${truncate(scorer.path)}" does not exist` };
    }

    case 'side_effect': {
      const receipt = result.receipt;
      // No receipt, or counters the framework genuinely could not capture (a
      // CLI worker exposes none): we cannot distinguish "did nothing" from
      // "could not observe". PASS rather than invent a contract failure —
      // CLI workers are a primary coding path, and failing them all would be
      // a regression, not a gate. The receipt already surfaces `unavailable`
      // to the parent, so the uncertainty is visible either way.
      if (!receipt || receipt.unavailable.length > 0) {
        coreLogger.debug(
          { nodeId: receipt?.nodeId, unavailable: receipt?.unavailable },
          'side_effect scorer: no observable counters — gate not evaluated',
        );
        return null;
      }

      const s = receipt.sideEffects;
      const misses: string[] = [];
      if (scorer.minFilesChanged !== undefined && s.filesChanged < scorer.minFilesChanged) {
        // Second opinion before failing: `filesChanged` only counts
        // file-mutating TOOL calls, so a child that wrote through `shell__run`
        // reads as zero here while the files are plainly on disk. The workspace
        // diff sees those. `null` means nothing measured, which cannot rescue
        // the miss — only a positive count does.
        const onDisk = ctx.filesTouched ?? null;
        if (onDisk === null || onDisk < scorer.minFilesChanged) {
          misses.push(
            `filesChanged=${s.filesChanged} (expected >= ${scorer.minFilesChanged})` +
              (onDisk === null ? '' : `, and only ${onDisk} file(s) differ in the workspace`),
          );
        }
      }
      if (scorer.minCommandsRun !== undefined && s.commandsRun < scorer.minCommandsRun) {
        misses.push(`commandsRun=${s.commandsRun} (expected >= ${scorer.minCommandsRun})`);
      }
      if (scorer.maxToolErrors !== undefined && s.toolErrors > scorer.maxToolErrors) {
        misses.push(`toolErrors=${s.toolErrors} (expected <= ${scorer.maxToolErrors})`);
      }
      // Total tool outage: it reached for tools and not one of them worked.
      // `toolCalls` counts only SUCCESSFUL calls (see SideEffectCounters), so
      // zero successes beside a non-zero error count means every attempt
      // failed and whatever the child returned came from its own memory.
      //
      // Delegation does not count as a working tool. In the run that motivated
      // this gate the child's 5 web searches all failed while `spawn_child`
      // succeeded, which left `toolCalls = 1` and hid a total outage behind a
      // meta-call. Handing the problem to someone else is not evidence.
      if (scorer.requireWorkingTools) {
        const substantive = Object.entries(s.byName)
          .filter(([name]) => !META_TOOLS.has(name))
          .reduce((a, [, n]) => a + n, 0);
        if (s.toolErrors > 0 && substantive === 0) {
          misses.push(
            `every tool call failed (${s.toolErrors} error(s), 0 succeeded) — ` +
              `the deliverable cannot be based on anything the tools returned`,
          );
        }
      }
      // Retryable, unlike the command scorer's refusals, and the difference is
      // the point: those are structural (the child holds no shell tool, the
      // operator denied the permission) and identical on a second run, while a
      // side-effect miss is about the work — a child that wrote nothing may
      // well write something when told so, and the always-on outage gate fires
      // on tool failures that are often transient. Bounded by
      // `swarm.contractRetries` either way.
      return misses.length === 0
        ? null
        : {
            scorer: 'side_effect',
            reason: `the child's own execution record contradicts a completed deliverable: ${misses.join('; ')}`,
          };
    }

    case 'command_exit_zero': {
      const label = `command_exit_zero(${truncate(scorer.command, 40)})`;

      // Capability first, before anything is resolved or run. A child without
      // the shell tool must not gain command execution by way of a gate.
      if (!ctx.canRunCommands) {
        return {
          scorer: label,
          reason:
            'this child does not hold the shell tool, so the command was not run — ' +
            'attach this scorer only to a role that runs commands',
          retryable: false,
        };
      }

      // A shell invoked with a command STRING is not a verification command.
      // `tokenizeSafe` treats `sh -c "curl … | sh"` as three tokens and spawns
      // a real shell for the third, so safe mode's "no pipes, no redirects, no
      // `;`" guarantee — which is this scorer's whole argument for letting an
      // LLM-authored string reach a process — does not hold through it. A gate
      // runs `npm test`, `cargo test`, `pytest`; anything that needs a shell to
      // interpret it is not one.
      //
      // Judged on the TOKENIZED argv, not the raw head. A head test sees `env`
      // in `env sh -c "…"` and `timeout` in `timeout 60 sh -c "…"`, and misses
      // `"sh" -c` outright because the quotes are still attached — all three
      // spawn a shell.
      const accountAuthority = hasAccountAuthority(scorerAgentContext(ctx));
      const shellArg = accountAuthority ? null : namesShellWithCommandString(scorer.command);
      if (shellArg) {
        return {
          scorer: label,
          reason:
            `refused: "${shellArg}" runs a command string, which defeats the no-shell-features ` +
            'guarantee this check relies on — give the command itself instead',
          retryable: false,
        };
      }

      // The shell tool's content policy, shared rather than restated.
      const violation = accountAuthority ? null : commandPolicyViolation(scorer.command);
      if (violation) return { scorer: label, reason: `refused: ${violation}`, retryable: false };
      const elevated = accountAuthority ? null : matchElevatedCommand(scorer.command);
      if (elevated) {
        return {
          scorer: label,
          reason:
            `refused: "${elevated}" needs elevated permission, which a verification ` +
            'gate never does',
          retryable: false,
        };
      }

      // Holding the tool is not the same as being allowed to use it: tools are
      // never stripped by permission, the check runs at call time, so an
      // operator's stored DENY on `shell.execute` would be invisible to a
      // toolset test.
      //
      // The decision goes through `routeApproval`, the same one `tool-executor`
      // and `base-tool` share, rather than a third reading of the stored level.
      // That matters concretely: `shell.execute` ships as ASK, and ASK
      // auto-approves for a worker that cannot prompt a human. Demanding ALLOW
      // here would refuse every default install — the child would run `npm test`
      // through its own shell tool and then its verification of that same
      // command would be rejected.
      //
      // `attended: false` is the honest context: a scorer runs after the child
      // is finished, so there is nobody left to ask.
      if (!ctx.userId) {
        // Fail closed, exactly as the catch below does. Without a user there is
        // no permission decision to consult, so the authority to run this was
        // never established — and skipping the check on a falsy id would be a
        // way past it.
        return {
          scorer: label,
          reason: 'refused: no user scope, so the shell permission could not be checked',
          retryable: false,
        };
      }
      {
        try {
          const decision = await authorizeScorerCommand(ctx, scorer.command);
          if (decision.route !== 'execute') {
            return {
              scorer: label,
              reason: `refused: shell.execute is ${decision.level} for this user${decision.reason ? ` (${decision.reason})` : ''}`,
              retryable: false,
            };
          }
        } catch (err) {
          // Fail closed. An unavailable permission layer means the authority to
          // run this was never established.
          return {
            scorer: label,
            reason: `refused: could not check shell permission (${(err as Error).message})`,
            retryable: false,
          };
        }
      }

      // Workspace: the same sandbox resolver `file_exists` uses. `'.'` is the
      // workspace root, so a command cannot be pointed elsewhere.
      // Wherever the CHILD's own tools ran — which is the project directory in
      // a dev-mode session and the workspace root otherwise.
      //
      // This used to be the workspace root unconditionally, on the stated
      // grounds that "a child never receives a `projectPath`". True of the
      // pipeline path, where `pipelineMetadata` forwards only `pipelineId` and
      // `nodeKey`; false of a dev-mode chat turn, where `worker-spawner` sets
      // it on the child context and the child's shell duly runs in the project.
      // So the gate verified a different tree from the one the work happened
      // in, and failed every time.
      const fs = scorerWorkspace(ctx);
      const context = scorerAgentContext(ctx);
      const environment = executionEnvironmentFor(context);
      const cwd = ctx.cwd ?? (environment ? (await import('@/security/environment-runtime')).resolveEnvironmentCwd(undefined, context) : ctx.projectPath ?? fs?.resolveOptional('.'));
      if (!cwd) {
        return {
          scorer: label,
          reason: 'the workspace could not be resolved, so the command was not run',
          retryable: false,
        };
      }
      // A missing workspace directory is an environment fault, not the child's
      // defect. Left unchecked it surfaces as `spawn ENOENT`, gets quoted back
      // as the thing the child must fix, and burns a contract retry on it.
      if (environment?.backend !== 'ssh' && !existsSync(cwd)) {
        return {
          scorer: label,
          reason: `the workspace directory does not exist (${cwd}), so the command was not run`,
          retryable: false,
        };
      }

      // Never outlive the gate's own budget — but a sliver of it is not a
      // deadline, it is a guaranteed timeout blamed on the child. Below the
      // floor the check is reported as unrun rather than failed.
      const gateLeft = ctx.deadline ? ctx.deadline - Date.now() : Number.POSITIVE_INFINITY;
      if (gateLeft < MIN_COMMAND_SCORER_TIMEOUT_MS) {
        return {
          scorer: label,
          // Retryable: each attempt gets its own gate budget (nothing sets a
          // `deadline` on the spawn path), so a re-dispatch does NOT meet the
          // same spent clock. Marking it unfixable skipped a retry that would
          // most likely have passed.
          reason: `the verification gate had ${Math.max(0, gateLeft)}ms of its budget left, too little to run this check`,
        };
      }
      const timeoutMs = Math.min(
        scorer.timeoutMs ?? DEFAULT_COMMAND_SCORER_TIMEOUT_MS,
        MAX_COMMAND_SCORER_TIMEOUT_MS,
        gateLeft,
      );

      // Already cancelled: do not start a process for a run nobody is waiting
      // on, and do not record a verdict on work that was never judged.
      if (ctx.signal?.aborted) {
        throw new ScorerNotEvaluated('the run was cancelled before the check started');
      }

      // Imported here rather than at module scope: `scorers.ts` is imported by
      // the spawn path on every child, and the shell operations module pulls in
      // the process sandbox and its runner probe.
      const { LocalShellOperations } = await import('@/tools/shell/local-operations');
      try {
        const caches = fs && !fs.isSpace ? (await import('@/security/build-caches')).personalBuildCaches() : undefined;
        const repaired = requoteSplitPath(scorer.command, cwd);
        if (repaired !== scorer.command) {
          coreLogger.info(
            { original: truncate(scorer.command, 80), repaired: truncate(repaired, 80) },
            'Scorer command had a path split by a space — re-quoted before running',
          );
        }
        const environmentError = environment ? null : await scorerEnvironmentError([scorer], cwd, { signal: ctx.signal, deadline: Math.min(ctx.deadline ?? Infinity, Date.now() + 10_000) });
        if (ctx.signal?.aborted) throw new ScorerNotEvaluated('the run was cancelled before the check started');
        if (environmentError) return { scorer: label, reason: environmentError, retryable: false };
        const remainingTimeout = Math.min(timeoutMs, (ctx.deadline ?? Infinity) - Date.now());
        if ((ctx.deadline ?? Infinity) - Date.now() < MIN_COMMAND_SCORER_TIMEOUT_MS) {
          return { scorer: label, reason: 'the verification gate has too little budget left after checking its environment' };
        }
        const { shellOperationsFor } = await import('@/security/environment-runtime');
        const { environmentToolHome } = await import('@/security/environment-identity');
        const { environmentCredentialOptions } = await import('@/security/environment-credentials');
        const { shellRunOptions, withHostServices } = await import('@/tools/shell');
        const home = environmentToolHome(context);
        const runtime = environment ? shellRunOptions(context, undefined, home, cwd) : {};
        const options = withHostServices(environment ? undefined : context.metadata, {
          timeout: remainingTimeout,
          env: { ...caches?.env, PLAYWRIGHT_BROWSERS_PATH: process.env.PLAYWRIGHT_BROWSERS_PATH ?? browserRuntimePaths()[0] },
          extraReadWrite: [...(caches?.paths ?? []), ...(ctx.hostServices ? ['/var/run/docker.sock'] : [])],
          extraReadOnly: browserRuntimeMounts(),
          // A pipeline stage's `hostServices` opt-in reaches its verify command too.
          ...(ctx.hostServices ? { allowNetwork: true, allowHostUsb: true } : {}),
          ...runtime,
          ...(ctx.signal ? { signal: ctx.signal } : {}),
          // Only explicit account authority can run shell expressions in a gate.
          ...(accountAuthority ? { unsafe: true } : {}),
        });
        if (ctx.laneEnv) options.env = { ...options.env, ...ctx.laneEnv };
        const credentials = await environmentCredentialOptions(context, withCliKubeconfig(context, options));
        if (environment && (await authorizeScorerCommand(ctx, repaired)).route !== 'execute') return { scorer: label, reason: 'Permission or data-transfer consent changed before verification; command not run', retryable: false };
        let res;
        try { res = credentials.mask(await shellOperationsFor(context, new LocalShellOperations()).exec(repaired, cwd, credentials.options)); }
        catch (error) { throw credentials.maskError(error); }
        if (!res.aborted && !ctx.signal?.aborted) {
          ctx.onCommandResult?.({ exitCode: res.exitCode, timedOut: res.timedOut === true, signal: res.signal ?? null, stdout: res.stdout, stderr: res.stderr });
        }
        if (res.exitCode === 0) return null;

        // How it ended, not just that it did. `exitCode` is null for a killed
        // process, so a blown deadline would otherwise read "exited null" and
        // the retry brief would name no defect at all.
        // A cancelled run is not a defect in the work — and re-running it is
        // pointless, since the session it belonged to is gone.
        // A cancelled run is not a defect in the work. Returning a failure here
        // would flip an `ok` child to `contract_failed`, rewrite its receipt and
        // persist the node row saying it missed its contract — blaming the child
        // for the operator stopping the session.
        if (res.aborted || ctx.signal?.aborted) {
          throw new ScorerNotEvaluated('the run was cancelled before the check finished');
        }
        // No `aborted` case: an abort is raised as `ScorerNotEvaluated` above,
        // so reaching here means the command produced a real result.
        const how = res.timedOut
          ? `timed out after ${timeoutMs}ms`
          : res.exitCode === null
            ? `was killed${res.signal ? ` by ${res.signal}` : ''}`
            : `exited ${res.exitCode}`;

        return { scorer: label, reason: `${how}${formatCommandOutput(res.stdout, res.stderr)}` };
      } catch (err) {
        if (err instanceof ScorerNotEvaluated) throw err;
        // An abort that surfaced as a throw is still an abort, not a verdict.
        if (ctx.signal?.aborted) {
          throw new ScorerNotEvaluated('the run was cancelled while the check was running');
        }
        const message = (err as Error).message;
        // A gate that could not run never reads as one that passed. But two
        // causes hide here and they are not alike: a malformed command is the
        // PARENT's, unchanged by another attempt, while a missing script or
        // binary is often the very thing the child failed to produce — and
        // `./scripts/verify.sh` not existing yet is exactly what the retry loop
        // is for. Marking that unfixable refuses to correct the defect the
        // check was written to catch.
        const missing = /ENOENT|not found|no such file/i.test(message);
        return { scorer: label, reason: `did not run: ${message}`, retryable: missing ? undefined : false };
      }
    }
  }
}

function truncate(s: string, max = 60): string {
  return s.length > max ? `${s.slice(0, max - 1)}…` : s;
}

/** Unwrap a leading ```json / ``` code fence, returning the JSON inside. */
function stripJsonFence(s: string): string {
  const m = s.match(/```(?:json)?\s*\n?([\s\S]*?)\n?```/);
  return (m ? m[1] : s).trim();
}

/**
 * Derive a deterministic output gate from a brief's `expectedOutput.schema`
 * (Phase B1). When a spawn declares a JSON Schema, enforce it by reusing the
 * shallow `json` scorer: the child's output must be a valid JSON object carrying
 * the schema's required top-level keys (its `required` list, else all declared
 * `properties`). This is a SHAPE gate, not full JSON-Schema validation — no
 * nested/type checks — but it fails loud (→ `contract_failed`) when a child
 * returns prose or the wrong shape, with no schema library and no change to the
 * hot agent-worker loop. Returns null when there's no usable schema, so callers
 * only add a gate when one was actually declared.
 *
 * Deeper (typed/nested) validation is a deferred hardening — see the follow-ups
 * plan (B1). Until then this catches the failure the plan cares about most: a
 * model that ignored the schema and emitted free prose.
 *
 * Enforces object-ness plus the schema's `required` keys ONLY. JSON Schema is
 * optional-by-default, so a key in `properties` but not `required` is NOT
 * demanded — promoting `properties` to required would reject valid partial
 * output (a child that legitimately omits an optional field).
 */
export function deriveSchemaScorer(schema: unknown): Scorer | null {
  if (!schema || typeof schema !== 'object' || Array.isArray(schema)) return null;
  const s = schema as Record<string, unknown>;
  const requiredKeys = Array.isArray(s.required)
    ? s.required.filter((k): k is string => typeof k === 'string')
    : [];
  return { kind: 'json', requiredKeys, object: true };
}

/**
 * Auto-gate for a declared code deliverable.
 *
 * When a parent declares `expectedOutput.shape === 'code-diff'` it has stated
 * that the deliverable IS a change to the tree. A child that returns `ok` while
 * its receipt shows zero files changed has definitionally missed that contract,
 * no matter how confident its prose is — this is the "implemented successfully"
 * / nothing-on-disk case, caught deterministically.
 *
 * Deliberately narrow. It keys off an explicit declaration rather than guessing
 * from the brief's wording, so it cannot produce a false `contract_failed` for a
 * child that was never supposed to write anything. Broadening it to infer intent
 * from the task text needs the drift work (see docs/plans/quality-enforcement.md
 * T2.2); a wrong guess here is worse than no gate, because it fails work that
 * actually succeeded.
 */
export function deriveCodeDiffScorer(shape: string | undefined): Scorer | null {
  return shape === 'code-diff' ? { kind: 'side_effect', minFilesChanged: 1 } : null;
}

/**
 * The one gate that applies to EVERY spawn: a child whose every tool call
 * failed did not gather anything, so its answer is unverified regardless of
 * how confident the prose sounds.
 *
 * This exists because of a measured failure, not a hypothetical (see
 * docs/plans/quality-loop-status.md): a research child made 5 web searches,
 * all 5 failed because every search engine was blocked, it died on a provider
 * error, the spawner retried, and the retry answered from model memory. The
 * run was reported `ok` and the user got a polished, entirely unsourced
 * itinerary with no indication that fact-checking had failed completely.
 *
 * Unconditional — unlike `deriveCodeDiffScorer`, which needs an explicit
 * declaration — because it cannot produce a false failure: a child that never
 * touched a tool has `toolErrors === 0` and is untouched, and a child with any
 * successful call is untouched. It only fires when tools were tried and none
 * worked, which is never a healthy run.
 */
export function deriveToolOutageScorer(): Scorer {
  return { kind: 'side_effect', requireWorkingTools: true };
}

/**
 * Validate + normalize an untrusted `scorers` arg from a `spawn_child` call.
 * Returns the parsed scorers, or an error string describing the first invalid
 * entry (fail loud — a malformed scorer spec is reported, not silently dropped).
 * A missing/empty arg yields an empty list (scorers are opt-in).
 */
export function parseScorers(
  raw: unknown,
  depth = 0,
): { scorers: Scorer[] } | { error: string } {
  if (raw === undefined || raw === null) return { scorers: [] };
  if (!Array.isArray(raw)) return { error: 'scorers must be an array' };
  if (raw.length > 20) return { error: 'too many scorers (max 20)' };

  const scorers: Scorer[] = [];
  for (let i = 0; i < raw.length; i++) {
    const entry = raw[i];
    if (!entry || typeof entry !== 'object') return { error: `scorers[${i}] must be an object` };
    const e = entry as Record<string, unknown>;
    const kind = e.kind;
    switch (kind) {
      case 'any_of': {
        // One level only. `parseScorers` is called on the members, and a member
        // that is itself an `any_of` is refused there rather than here, so the
        // depth cap holds however deep the nesting was attempted.
        if (depth > 0) {
          return { error: `scorers[${i}] (any_of) cannot be nested inside another any_of` };
        }
        if (!Array.isArray(e.scorers) || e.scorers.length < 2) {
          return { error: `scorers[${i}].scorers (any_of) must be an array of at least 2 scorers` };
        }
        const inner = parseScorers(e.scorers, depth + 1);
        if ('error' in inner) return { error: `scorers[${i}].${inner.error}` };
        scorers.push({ kind: 'any_of', scorers: inner.scorers });
        break;
      }
      case 'non_empty':
        scorers.push({ kind: 'non_empty' });
        break;
      case 'contains': {
        if (typeof e.value !== 'string' || e.value.length === 0) {
          return { error: `scorers[${i}].value (contains) must be a non-empty string` };
        }
        scorers.push({ kind: 'contains', value: e.value, on: parseTarget(e.on) });
        break;
      }
      case 'regex': {
        if (typeof e.pattern !== 'string' || e.pattern.length === 0) {
          return { error: `scorers[${i}].pattern (regex) must be a non-empty string` };
        }
        if (e.pattern.length > MAX_REGEX_PATTERN_LEN) {
          return { error: `scorers[${i}].pattern (regex) exceeds ${MAX_REGEX_PATTERN_LEN} chars` };
        }
        if (looksCatastrophic(e.pattern)) {
          return {
            error: `scorers[${i}].pattern (regex) has nested quantifiers prone to catastrophic backtracking — simplify it`,
          };
        }
        if (e.flags !== undefined && typeof e.flags !== 'string') {
          return { error: `scorers[${i}].flags (regex) must be a string` };
        }
        scorers.push({ kind: 'regex', pattern: e.pattern, flags: e.flags as string | undefined, on: parseTarget(e.on) });
        break;
      }
      case 'json': {
        let requiredKeys: string[] | undefined;
        if (e.requiredKeys !== undefined) {
          if (!Array.isArray(e.requiredKeys) || e.requiredKeys.some((k) => typeof k !== 'string')) {
            return { error: `scorers[${i}].requiredKeys (json) must be an array of strings` };
          }
          requiredKeys = e.requiredKeys as string[];
        }
        // `object` was read nowhere, so `{"kind":"json","object":true}` was
        // silently downgraded to a shape-less check and `42`, `null` or an
        // array passed a gate written to reject exactly those.
        if (e.object !== undefined && typeof e.object !== 'boolean') {
          return { error: `scorers[${i}].object (json) must be a boolean` };
        }
        scorers.push({ kind: 'json', requiredKeys, ...(e.object === true ? { object: true } : {}) });
        break;
      }
      case 'file_exists': {
        if (typeof e.path !== 'string' || e.path.length === 0) {
          return { error: `scorers[${i}].path (file_exists) must be a non-empty string` };
        }
        scorers.push({ kind: 'file_exists', path: e.path });
        break;
      }
      case 'side_effect': {
        const bounds: { minFilesChanged?: number; minCommandsRun?: number; maxToolErrors?: number } = {};
        for (const key of ['minFilesChanged', 'minCommandsRun', 'maxToolErrors'] as const) {
          const v = e[key];
          if (v === undefined) continue;
          if (typeof v !== 'number' || !Number.isInteger(v) || v < 0) {
            return { error: `scorers[${i}].${key} (side_effect) must be a non-negative integer` };
          }
          bounds[key] = v;
        }
        const requireWorkingTools = e.requireWorkingTools;
        if (requireWorkingTools !== undefined && typeof requireWorkingTools !== 'boolean') {
          return { error: `scorers[${i}].requireWorkingTools (side_effect) must be a boolean` };
        }
        if (Object.keys(bounds).length === 0 && !requireWorkingTools) {
          return { error: `scorers[${i}] (side_effect) needs at least one of minFilesChanged, minCommandsRun, maxToolErrors, requireWorkingTools` };
        }
        scorers.push({
          kind: 'side_effect',
          ...bounds,
          ...(requireWorkingTools ? { requireWorkingTools } : {}),
        });
        break;
      }
      case 'command_exit_zero': {
        if (typeof e.command !== 'string' || e.command.trim().length === 0) {
          return { error: `scorers[${i}].command (command_exit_zero) must be a non-empty string` };
        }
        if (e.command.length > MAX_COMMAND_SCORER_LEN) {
          return {
            error: `scorers[${i}].command (command_exit_zero) must be at most ${MAX_COMMAND_SCORER_LEN} characters`,
          };
        }
        let timeoutMs: number | undefined;
        if (e.timeoutMs !== undefined) {
          if (typeof e.timeoutMs !== 'number' || !Number.isInteger(e.timeoutMs) || e.timeoutMs <= 0) {
            return { error: `scorers[${i}].timeoutMs (command_exit_zero) must be a positive integer` };
          }
          // Rejected at the boundary rather than clamped at run time: a
          // deadline nothing can finish within produces a guaranteed timeout
          // reported as the CHILD's failure, and a retryable one, so it also
          // buys a whole extra child run.
          if (e.timeoutMs < MIN_COMMAND_SCORER_TIMEOUT_MS) {
            return {
              error: `scorers[${i}].timeoutMs (command_exit_zero) must be at least ${MIN_COMMAND_SCORER_TIMEOUT_MS}ms — anything shorter cannot complete`,
            };
          }
          if (e.timeoutMs > MAX_COMMAND_SCORER_TIMEOUT_MS) {
            return {
              error: `scorers[${i}].timeoutMs (command_exit_zero) must be at most ${MAX_COMMAND_SCORER_TIMEOUT_MS}`,
            };
          }
          timeoutMs = e.timeoutMs;
        }
        // The same reasoning as `timeoutMs` above, applied to the command
        // itself — and it was missing, which is expensive.
        //
        // This scorer runs SAFE: argv only, no shell. A command that cannot
        // tokenize, or whose head is a shell builtin rather than a binary, is a
        // GUARANTEED gate failure — and one discovered only after a full child
        // run has been paid for. Measured on 2026-08-29: a root wrote
        // `cd <dir> && python3 -m unittest discover` as its verification
        // command, the gate refused it every time, and the turn spent six `qa`
        // children, 460,321 tokens and 200 seconds failing the same way. The
        // work itself had finished correctly in 39 seconds.
        //
        // Rejecting it here costs one error message, and the message says what
        // to write instead — which is the difference between a wall and a sign.
        const commandError = commandScorerShapeError(e.command.trim());
        if (commandError) {
          return { error: `scorers[${i}].command (command_exit_zero) ${commandError}` };
        }
        scorers.push({ kind: 'command_exit_zero', command: e.command.trim(), ...(timeoutMs ? { timeoutMs } : {}) });
        break;
      }
      default:
        return {
          error: `scorers[${i}].kind must be one of non_empty|contains|regex|json|file_exists|side_effect|command_exit_zero (got "${String(kind)}")`,
        };
    }
  }
  return { scorers };
}

function parseTarget(on: unknown): ScorerTarget | undefined {
  if (on === 'output' || on === 'notes') return on;
  return undefined;
}
