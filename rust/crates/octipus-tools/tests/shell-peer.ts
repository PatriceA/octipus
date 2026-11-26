/**
 * Node side of tests/shell_parity.rs: answers the ops in the JSON file
 * argv[2] with the shell tool's own functions (src/tools/shell) and prints
 * one JSON array of answers.
 *
 *   shell-peer.ts <ops.json>
 *
 * Ops:
 *   { command }        every policy decision for one command string, and the
 *                      pre-spawn refusal of exec/spawnBackground (their cwd
 *                      check always refuses after it, so nothing is spawned)
 *   { source }         withoutOwnedTempCleanup
 *   { exit: [cmd, code, stderr?] }   interpretExit
 *   { timeout: [requested, metadata] }   effectiveShellTimeout
 *   { network: options }                 resolveAllowNetwork
 *   { hostServices: [metadata, options] } withHostServices
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync } from 'node:fs';
import { ToolNotExecutedError } from '@/core/tool-execution-error';
import { shellCommandSegments } from '@/tools/shell/command-positions';
import { interpretExit } from '@/tools/shell/exit-code-semantics';
import { effectiveShellTimeout, ShellTool, withHostServices } from '@/tools/shell/index';
import { LocalShellOperations, resolveAllowNetwork } from '@/tools/shell/local-operations';
import { withoutOwnedTempCleanup } from '@/tools/shell/owned-temp-cleanup';
import { commandPolicyViolation, matchDestructiveCommand, matchElevatedCommand, tokenizeSafe } from '@/tools/shell/policy';

type Op = {
  command?: string; source?: string; exit?: [string, number, string?];
  timeout?: [unknown, Record<string, unknown> | undefined]; network?: { unsafe?: boolean; allowNetwork?: boolean };
  hostServices?: [Record<string, unknown> | undefined, Record<string, unknown>];
};

const tool = new ShellTool() as unknown as { resolvePermissionAction(command: string): string };
const ops = new LocalShellOperations();

/** The refusal before spawn; `allowedCwdRoots: []` refuses every cwd, so a command that passes stops there. */
async function refusal(run: () => Promise<unknown>): Promise<unknown> {
  try {
    await run();
    return { spawned: true };
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    return err instanceof ToolNotExecutedError ? { notExecuted: message } : { error: message };
  }
}

const answers: unknown[] = [];
for (const op of JSON.parse(readFileSync(process.argv[2], 'utf8')) as Op[]) {
  if (op.command !== undefined) {
    const c = op.command;
    answers.push({
      tokenize: tokenizeSafe(c),
      segments: shellCommandSegments(c),
      violation: commandPolicyViolation(c),
      elevated: matchElevatedCommand(c),
      destructive: matchDestructiveCommand(c),
      action: tool.resolvePermissionAction(c),
      exec: await refusal(() => ops.exec(c, '/', { allowedCwdRoots: [] })),
      background: await refusal(() => ops.spawnBackground(c, '/', { allowedCwdRoots: [] })),
    });
  } else if (op.source !== undefined) {
    answers.push(withoutOwnedTempCleanup(op.source));
  } else if (op.exit) {
    answers.push(interpretExit(...op.exit));
  } else if (op.timeout) {
    answers.push(effectiveShellTimeout(...op.timeout));
  } else if (op.network) {
    answers.push(resolveAllowNetwork(op.network));
  } else if (op.hostServices) {
    answers.push(withHostServices(op.hostServices[0], op.hostServices[1]));
  } else {
    answers.push({ error: 'unknown op' });
  }
}
console.log(JSON.stringify(answers));
