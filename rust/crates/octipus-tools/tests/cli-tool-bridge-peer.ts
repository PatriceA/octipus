/**
 * Node side of tests/cli_tool_bridge_parity.rs: starts Node's own
 * startCliToolBridge (src/core/cli-tool-bridge.ts) with a scenario's tools and
 * scripted executor, prints `{ url, key }`, then one JSON line per event
 * (`execute`, `abandoned`, `undelivered`, `delivered`, command `reply`). The
 * Rust test drives the HTTP requests and sends commands on stdin, one JSON
 * line each: `release`, `inactive`, `disable`, `endApproval`, `toolNames`,
 * `close`. The Rust test interprets the same scenario for
 * octipus_tools::cli_agent::bridge.
 *
 *   cli-tool-bridge-peer.ts '<json scenario options>'
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { createInterface } from 'node:readline';
import type { ToolHandler } from '@/core/agent-base';
import { type BridgeResult, startCliToolBridge } from '@/core/cli-tool-bridge';

interface Step { gate?: string; approval?: string; delayMs?: number; result?: BridgeResult; throw?: string }
interface ToolSpec { name: string; description?: string; parameters?: unknown; replaySafety?: string; permissionAction?: string; executionTimeoutMs?: number }
interface Options {
  tools: ToolSpec[]; advertised?: string[]; behaviours?: Record<string, Step[]>;
  timeoutMs?: number; toolTimeoutFloorMs?: number; unqueued?: string[]; longWait?: string[]; blocked?: string[]; registered?: string[];
}

const options = JSON.parse(process.argv[2] ?? '{}') as Options;
const emit = (event: Record<string, unknown>) => process.stdout.write(`${JSON.stringify(event)}\n`);
const gates = new Map<string, { promise: Promise<void>; open: () => void }>();
const gate = (name: string) => {
  let entry = gates.get(name);
  if (!entry) {
    let open!: () => void;
    const promise = new Promise<void>(resolve => { open = resolve; });
    entry = { promise, open };
    gates.set(name, entry);
  }
  return entry;
};
const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));
let active = true;
let disabled = false;
const used = new Map<string, number>();
const handlers = options.tools.map(spec => ({
  name: spec.name, description: spec.description ?? '', parameters: spec.parameters as ToolHandler['parameters'],
  ...(spec.replaySafety ? { replaySafety: spec.replaySafety } : {}),
  ...(spec.permissionAction ? { permissionAction: spec.permissionAction } : {}),
  ...(spec.executionTimeoutMs ? { executionTimeoutMs: () => spec.executionTimeoutMs as number } : {}),
  execute: async () => null,
}) as unknown as ToolHandler);
const set = (names?: string[]) => names ? new Set(names) : undefined;

const bridge = await startCliToolBridge({
  tools: () => disabled ? [] : handlers,
  ...(options.advertised ? { advertisedTools: () => disabled ? [] : handlers.filter(h => options.advertised?.includes(h.name)) } : {}),
  ...(options.blocked ? { blocked: (name: string) => options.blocked?.includes(name) ?? false } : {}),
  ...(options.registered ? { registered: (name: string) => options.registered?.includes(name) ?? false } : {}),
  active: () => active,
  ...(options.timeoutMs !== undefined ? { timeoutMs: options.timeoutMs } : {}),
  ...(options.toolTimeoutFloorMs !== undefined ? { toolTimeoutFloorMs: options.toolTimeoutFloorMs } : {}),
  unqueued: set(options.unqueued),
  longWait: set(options.longWait),
  abandoned: name => emit({ ev: 'abandoned', name }),
  undelivered: name => emit({ ev: 'undelivered', name }),
  delivered: () => emit({ ev: 'delivered' }),
  execute: async (name, args) => {
    emit({ ev: 'execute', name, args });
    const steps = options.behaviours?.[name] ?? [];
    const index = used.get(name) ?? 0;
    used.set(name, index + 1);
    const step = steps[Math.min(index, steps.length - 1)] ?? {};
    if (step.approval) {
      bridge.setApprovalWaiting(true);
      await gate(step.approval).promise;
      bridge.setApprovalWaiting(false);
    }
    if (step.gate) await gate(step.gate).promise;
    if (step.delayMs) await sleep(step.delayMs);
    if (step.throw) throw new Error(step.throw);
    return step.result ?? { content: [{ type: 'text', text: JSON.stringify({ name, args }) }] };
  },
});
emit({ url: bridge.url, key: bridge.key });

for await (const line of createInterface({ input: process.stdin })) {
  const cmd = JSON.parse(line) as { cmd: string; gate?: string; reason?: string };
  if (cmd.cmd === 'release') gate(cmd.gate ?? '').open();
  else if (cmd.cmd === 'inactive') active = false;
  else if (cmd.cmd === 'disable') disabled = true;
  else if (cmd.cmd === 'endApproval') emit({ ev: 'reply', value: bridge.endApprovalWait(cmd.reason ?? '') });
  else if (cmd.cmd === 'toolNames') emit({ ev: 'reply', value: bridge.toolNames() });
  else if (cmd.cmd === 'close') { await bridge.close(); emit({ ev: 'reply', value: 'closed' }); }
}
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
