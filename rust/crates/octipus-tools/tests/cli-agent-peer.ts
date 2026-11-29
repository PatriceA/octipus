/**
 * Node side of tests/cli_agent_parity.rs: builds each scenario's launch with
 * Node's own CLIArgumentBuilder (src/core/cli-adapters.ts), runs it against
 * the fake CLI (tests/fake-cli.sh) and feeds the stream to Node's own
 * CLIOutputParser, then prints one JSON array of traces.
 *
 *   cli-agent-peer.ts '<json { root, fakeBin, scenarios }>'
 *
 * The process loop below is the process side of CLIAgentWorker.executeCLI
 * (src/core/cli-agent-worker.ts, spawn → stdout/close handlers) without the
 * worker's database, steering, budget and accounting layers, which the
 * worker itself owns; rust/crates/octipus-tools/src/cli_agent/run.rs ports
 * the same subset. Keep the two in step with executeCLI.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { execFileSync, spawn } from 'node:child_process';
import { lstatSync, mkdirSync, readdirSync, readFileSync, readlinkSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { agyIsolationError } from '@/core/agy-cli-runtime';
import { CLIArgumentBuilder, CLIOutputParser, disposeMuseHome, isCodexHookTrustWarning, museProtocolStep, museWorkspaceFor, prepareMuseHome, resolveCliMcpEntry } from '@/core/cli-adapters';
import { getShellGuardScriptPath, shellGuardBlockReason } from '@/core/cli-shell-guard';
import { grokToolIsolationError } from '@/core/grok-cli-runtime';
import { CLI_TOOLS } from '@/models/providers/cli-provider';

type Scenario = {
  name: string; adapter: string; displayName: string; prompt: string; settings: Record<string, unknown>;
  systemMessages: string[]; systemPrompt?: string; agentId?: string; connection?: Record<string, unknown>;
  resume?: { id: string; isFirstRun: boolean }; script: string[]; octipusToolsOnly?: boolean; timeoutMs?: number;
  permission?: unknown; permissionError?: string; bridged?: string[]; expectedConversation?: string;
  muse?: boolean; bridgeTools?: string[]; fakeSkills?: string; maxTokenBudget?: number; bufferOutput?: boolean;
};
type Signal = Record<string, unknown>;

const input = JSON.parse(process.argv[2]) as { root: string; fakeBin: string; scenarios: Scenario[];
  guard: { commands: string[]; payloads: string[] } };
// configuredCliBinary('muse') resolves through the server's PATH.
process.env.PATH = `${input.fakeBin}:${process.env.PATH ?? ''}`;

/** Every entry under `dir`, sorted, as `{ path, mode, content | link | dir }`. */
function snapshot(base: string, dir = base): unknown[] {
  let names: string[];
  try { names = readdirSync(dir).sort(); } catch { return []; }
  return names.flatMap(name => {
    const full = join(dir, name);
    const st = lstatSync(full);
    const path = full.slice(base.length + 1);
    if (st.isSymbolicLink()) return [{ path, link: readlinkSync(full) }];
    const mode = (st.mode & 0o777).toString(8);
    if (st.isDirectory()) return [{ path, mode, dir: true }, ...snapshot(base, full)];
    return [{ path, mode, content: readFileSync(full, 'utf8') }];
  });
}

function read(path: string): string {
  try { return readFileSync(path, 'utf8'); } catch { return '<missing>'; }
}

async function runScenario(s: Scenario): Promise<Record<string, unknown>> {
  const root = join(input.root, s.name);
  // One TMPDIR for every scenario, as os.tmpdir() is fixed in a real server
  // (Node caches the empty MCP config path per process).
  const tmp = join(input.root, 'tmp');
  const [home, work, out] = ['home', 'work', 'out'].map(d => join(root, d));
  for (const d of [tmp, home, work, out]) mkdirSync(d, { recursive: true });
  const scriptPath = join(root, 'script.txt');
  writeFileSync(scriptPath, s.script.join('\n') + '\n');
  process.env.HOME = home;
  process.env.TMPDIR = tmp;
  const shared = join(input.root, 'shared');
  mkdirSync(shared, { recursive: true });
  const wd = s.connection?.workingDirectory === '<WORK>' ? work : s.connection?.workingDirectory === '<SHARED>' ? shared : s.connection?.workingDirectory;
  const connection: Record<string, unknown> | undefined = s.connection ? { ...s.connection, workingDirectory: wd } : undefined;
  // The worker's muse step before the build (cli-agent-worker.ts: museWorkspaceFor, prepareMuseHome).
  const museEnv = { PATH: `${input.fakeBin}:/usr/bin:/bin`, HOME: home, FAKE_CLI_SKILLS: s.fakeSkills ?? '' };
  let museHome: string | undefined;
  let built;
  try {
    if (s.muse && connection) {
      const workspace = museWorkspaceFor(String(wd));
      museHome = await prepareMuseHome({ workspace, tools: s.bridgeTools ?? [], env: museEnv });
      connection.muse = { workspace, home: museHome };
    }
    built = new CLIArgumentBuilder().build(s.adapter, s.prompt, s.settings as never, s.systemMessages, s.systemPrompt ?? null,
      s.maxTokenBudget, s.agentId, connection as never, s.resume);
  } catch (err) {
    if (museHome) disposeMuseHome(museHome, museEnv);
    return { name: s.name, buildError: (err as Error).message };
  }
  const files = [...snapshot(tmp).map(f => ({ ...(f as object), root: 'tmp' })), ...snapshot(home).map(f => ({ ...(f as object), root: 'home' }))];
  const signals: Signal[] = [];
  const bridged = new Set(s.bridged ?? []);
  const parser = new CLIOutputParser('agent', 'model', (type, data) => signals.push({ emit: type, data }), {
    onContext: arg => signals.push({ cb: 'onContext', arg }),
    onCommentary: arg => signals.push({ cb: 'onCommentary', arg }),
    onTurn: () => signals.push({ cb: 'onTurn' }),
    onToolCall: () => signals.push({ cb: 'onToolCall' }),
    isBridgedTool: name => bridged.has(name),
    onTokenUsage: arg => signals.push({ cb: 'onTokenUsage', arg }),
    onTurnCount: arg => signals.push({ cb: 'onTurnCount', arg }),
    onRunError: arg => { signals.push({ cb: 'onRunError', arg }); runError ??= arg; },
    onVendorSession: arg => signals.push({ cb: 'onVendorSession', arg }),
    onSessionInit: () => signals.push({ cb: 'onSessionInit' }),
    onAllowance: arg => signals.push({ cb: 'onAllowance', arg }),
    onVendorReply: () => signals.push({ cb: 'onVendorReply' }),
  }, work);
  let runError: string | undefined;
  const cwd = built.cwd ?? work;
  const result = await new Promise<Record<string, unknown>>(resolve => {
    const proc = spawn(built.binary, built.args, {
      env: { PATH: `${input.fakeBin}:/usr/bin:/bin`, FAKE_CLI_OUT: out, FAKE_CLI_SCRIPT: scriptPath, ...built.env },
      cwd, stdio: ['pipe', 'pipe', 'pipe'], detached: true,
    });
    let stopped: string | undefined;
    let exited = false;
    proc.once('exit', () => { exited = true; });
    const stop = (reason: string) => {
      if (stopped) return;
      stopped = reason;
      try { proc.stdin?.destroy(); } catch { /* ignore */ }
      proc.kill('SIGTERM');
      setTimeout(() => { if (!exited) try { proc.kill('SIGKILL'); } catch { /* gone */ } }, 5000).unref();
    };
    proc.stdin.on('error', () => {});
    if (s.bufferOutput) signals.push({ emit: 'thought', data: { status: 'running', message: `${s.displayName} is running. Live progress and iteration counts are unavailable; output arrives when it finishes.` } });
    if (built.stdinPrompt) proc.stdin.write(built.stdinPrompt);
    if (!built.keepStdinOpen && !built.museTurn) proc.stdin.end();
    const timer = s.timeoutMs ? setTimeout(() => stop(`CLI agent ${s.displayName} timed out after ${s.timeoutMs}ms of active work`), s.timeoutMs) : undefined;
    let text = '';
    let stderr = '';
    let lineBuffer = '';
    let consecutiveNonJson = 0;
    let nonJsonWarned = false;
    let rawStdout = '';
    let isolationVerified = !s.octipusToolsOnly || s.adapter === 'Muse Code';
    let agyResultReceived = false;
    const parse = (event: Record<string, unknown>) => {
      const r = parser.parse(event, s.adapter);
      if (r) text = r.replace ? r.text : text + r.text;
    };
    const verifyIsolation = (event: Record<string, unknown>): boolean => {
      if (!s.octipusToolsOnly) return true;
      const agy = s.adapter === 'Antigravity';
      if (!isolationVerified && agy && event.event === 'result' && event.result && typeof event.result === 'object' && 'status' in event.result && event.result.status !== 'SUCCESS') {
        parse(event);
        stop(runError ?? 'CLI agent stopped');
        return false;
      }
      const init = agy ? event.event === 'init' : event.type === 'system' && event.subtype === 'init';
      const reason = !init && !isolationVerified ? `${s.displayName} did not provide verified scoped tool isolation before output.`
        : agy ? agyIsolationError(event, cwd, s.expectedConversation) : init ? grokToolIsolationError(event) : undefined;
      if (reason) { runError ??= reason; stop(reason); return false; }
      if (agy) {
        if (agyResultReceived) { const r = 'Antigravity emitted activity after its terminal result.'; runError ??= r; stop(r); return false; }
        if (event.event === 'result') agyResultReceived = true;
      }
      if (init) isolationVerified = true;
      return true;
    };
    proc.stdout.on('data', (chunk: Buffer) => {
      if (stopped) return;
      if (s.bufferOutput) { rawStdout += chunk.toString(); return; }
      lineBuffer += chunk.toString();
      const lines = lineBuffer.split('\n');
      lineBuffer = lines.pop() || '';
      for (const line of lines) {
        if (!line.trim() || stopped) continue;
        try {
          const event = JSON.parse(line);
          if (!verifyIsolation(event)) continue;
          if (built.museTurn) {
            const step = museProtocolStep(event, built.museTurn);
            if (step.write && proc.stdin?.writable) proc.stdin.write(step.write);
            if (step.end) proc.stdin?.end();
          }
          if (built.keepStdinOpen && event.type === 'control_request') {
            const answer = s.permissionError ? Promise.reject(new Error(s.permissionError)) : Promise.resolve(s.permission);
            answer.then(response => { if (!stopped && proc.stdin?.writable) proc.stdin.write(JSON.stringify(response) + '\n'); })
              .catch((err: Error) => { if (stopped) return; const r = `CLI permission protocol failed: ${err.message}`; runError ??= r; stop(r); });
            continue;
          }
          consecutiveNonJson = 0;
          parse(event);
          if (built.keepStdinOpen && event.type === 'result') proc.stdin?.end();
        } catch {
          if (++consecutiveNonJson >= 5 && !nonJsonWarned) {
            nonJsonWarned = true;
            signals.push({ emit: 'observation', data: { type: 'warning', message: `CLI ${s.displayName} is emitting non-JSON output; results may be incomplete`, sample: line.slice(0, 200) } });
          }
        }
      }
    });
    proc.stderr.on('data', (chunk: Buffer) => {
      stderr += chunk.toString();
      if (stderr.length > 8192) stderr = stderr.slice(-8192);
    });
    proc.on('close', (code, signal) => {
      clearTimeout(timer);
      if (s.bufferOutput) {
        const tool = CLI_TOOLS.find(t => t.name === s.displayName)!;
        try { text = tool.parseOutput(rawStdout, Date.now()).content; } catch { text = rawStdout.trim(); }
        parser.postParseBufferedEvents(s.displayName, rawStdout);
      } else if (lineBuffer.trim()) {
        try {
          const event = JSON.parse(lineBuffer);
          if (verifyIsolation(event)) parse(event);
        } catch {
          if (!text && lineBuffer.trim()) text = lineBuffer.trim();
        }
      }
      if (!isolationVerified && !runError) runError = `${s.displayName} did not provide verified scoped tool isolation before completion.`;
      if (s.adapter === 'Antigravity' && !agyResultReceived && !runError && !stopped && code === 0 && !signal) {
        runError = 'Antigravity exited without a terminal result; completion is unverified.';
      }
      const lost = parser.getOpenBackgroundTasks();
      if (lost.length) {
        const note = `CLI exited with ${lost.length} background task(s) still running: ${lost.join('; ')} — their work was lost`;
        signals.push({ emit: 'observation', data: { type: 'warning', message: note } });
        text = `${text}${text ? '\n\n' : ''}⚠ ${note}`;
      }
      let outcome: unknown;
      if (stopped) outcome = { stopped: { reason: stopped, text } };
      else if (runError) outcome = { failed: runError };
      else if (code !== 0 || signal) {
        const diagnostic = stderr.split('\n').filter(line => !isCodexHookTrustWarning(line)).join('\n').trim().slice(-1000);
        outcome = { failed: `CLI ${built.binary} exited with ${signal ? `signal ${signal}` : `code ${code ?? 'unknown'}`}: ${diagnostic || 'no failure diagnostic reported'}` };
      } else outcome = { completed: text || '(no response)' };
      for (const path of [...(built.cleanupPaths ?? []), built.env?.VIBE_HOME]) if (path) rmSync(path, { recursive: true, force: true });
      if (museHome) disposeMuseHome(museHome, museEnv);
      resolve({ outcome, exitCode: code, signal, stderr, counters: parser.getSideEffectCounters() });
    });
  });
  return {
    name: s.name,
    built: { binary: built.binary, args: built.args, stdinPrompt: built.stdinPrompt, keepStdinOpen: !!built.keepStdinOpen,
      env: built.env ?? {}, cwd: built.cwd, cleanupPaths: built.cleanupPaths ?? [], museTurn: built.museTurn },
    files,
    signals,
    ...result,
    fake: { argv: read(join(out, 'argv')).split('\0').slice(0, -1), cwd: read(join(out, 'cwd')), env: read(join(out, 'env')), stdin: read(join(out, 'stdin')) },
  };
}

const traces = [];
for (const s of input.scenarios) traces.push(await runScenario(s));
// The guard itself: the decision, and Node's real hook script on each payload.
process.env.TMPDIR = join(input.root, 'tmp');
const guard = {
  reasons: input.guard.commands.map(command => shellGuardBlockReason(command)),
  hook: input.guard.payloads.map(payload => execFileSync(process.execPath, [getShellGuardScriptPath()], { input: payload, encoding: 'utf8' })),
};
process.stdout.write(JSON.stringify({ node: process.execPath, entry: resolveCliMcpEntry(join(process.cwd(), 'src/core')), traces, guard }) + '\n');
