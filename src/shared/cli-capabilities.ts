export interface CliModelOption { id: string; label: string; tier?: string }

/** Vendor identity used by CLI model discovery and credential scoping. */
export type CliModelProvider = 'anthropic' | 'google' | 'openai' | 'mistral' | 'zai' | 'moonshot' | 'grok' | 'meta' | 'github';

/**
 * Product-facing CLI adapter limits, shared by backend, web and TUI.
 * Pure: no node imports, so the web bundle can use it.
 */
export interface CliCapabilitySource {
  /** Whole result arrives at process exit (no streamed events). */
  bufferOutput?: boolean;
  /** Every action goes through the session's Octipus tools. */
  octipusToolsOnly?: boolean;
  /** How the CLI reaches its Octipus tools; defaults to a per-run MCP config. */
  toolBridge?: 'mcp' | 'terminal';
  name?: string;
  adapter?: string;
}

/**
 * Model ids of the CLI adapters whose every action goes through the run's
 * Octipus tools (`octipus_tools_only` in
 * rust/crates/octipus-tools/src/cli_agent/worker.rs; a Rust test keeps the
 * two lists equal). Only these CLIs can be the Companion model.
 */
export const OCTIPUS_TOOLS_ONLY_CLI_MODELS: readonly string[] = ['cli/antigravity', 'cli/agy', 'cli/gemini', 'cli/gemini-cli', 'cli/copilot', 'cli/github-copilot', 'cli/muse', 'cli/grok-build', 'cli/grok'];

/** `cli_tool_for` matching: the id itself, or the id followed by `/<model>`. */
export function runsWithOctipusToolsOnly(modelId: string): boolean {
  return OCTIPUS_TOOLS_ONLY_CLI_MODELS.some(id => modelId === id || modelId.startsWith(`${id}/`));
}

/**
 * Why an adapter is refused in shared spaces and on personal models (its
 * `CLI_SPACE_MODES` entry is null). Shown by the model pickers and returned
 * by every refusal, so the user learns the reason instead of a bare failure.
 */
export const CLI_SPACE_REFUSALS: Readonly<Record<string, string>> = {
  'Mistral Vibe': 'it has no mode in which its own tools stay behind Octipus\'s permission checks',
  'Muse Code': 'it keeps one login and its session logs in the server account\'s ~/.config/muse and ~/.local/share/muse, which Octipus cannot yet separate per member or per credential',
};

export function describeCliCapabilities(tool: CliCapabilitySource): string {
  const buffered = tool.bufferOutput === true;
  const refusal = CLI_SPACE_REFUSALS[tool.adapter ?? tool.name ?? ''];
  return `${tool.toolBridge === 'terminal' ? 'Octipus tools via terminal bridge' : 'Octipus tools via scoped MCP'} · visible plans and feedback · ` +
    `${buffered ? 'activity reported at completion' : 'streamed activity'}. ` +
    'Guidance arrives with the next Octipus tool response. ' +
    (buffered ? 'Late guidance is reported with the result and needs another message. ' : 'Late guidance can use a bounded follow-up turn. ') +
    (tool.octipusToolsOnly ? 'All actions use this session’s Octipus permissions; vendor-native tools are disabled.'
      : 'Octipus tool approvals use this session; vendor-native controls vary.') +
    (refusal ? ` Not available in shared spaces or on personal models: ${refusal}.` : '');
}

/** Additive flags a managed (bridge-scoped) run accepts per adapter. Keyed by adapter identity, not model name. */
export const SCOPED_EXTRA_ARGS: Record<string, { flags: readonly string[]; values: Record<string, readonly string[]> }> = {
  'Claude Code': {
    flags: ['--no-session-persistence', '--disable-slash-commands', '--no-chrome'],
    values: { '--effort': ['low', 'medium', 'high', 'xhigh', 'max'] },
  },
  'Codex CLI': { flags: ['--strict-config'], values: { '--color': ['auto', 'always', 'never'] } },
  'Mistral Vibe': { flags: [], values: {} },
  'Muse Code': { flags: [], values: { '--reasoning-effort': ['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra'] } },
  'Grok Build': { flags: [], values: {} },
  Copilot: { flags: [], values: { '--reasoning-effort': ['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'] } },
  Antigravity: { flags: ['--disable-slash-commands'], values: { '--effort': ['low', 'medium', 'high', 'xhigh', 'max'] } },
};

/**
 * Which CLIs can continue a previous session, and how the id is obtained.
 *
 * `caller-minted` means we generate the id and pass it on the first run
 * (Claude's `--session-id <uuid>`), so there is nothing to scrape and no
 * window where a run has no id. `captured` means the CLI assigns the id and
 * we read it out of its machine output (Codex `thread.started.thread_id`).
 *
 * Antigravity captures init.conversation_id in stream-json mode. Vibe is absent
 * because resume depends on log_interactions staying enabled in user config.
 * Muse Code is caller-minted (UUIDv7): session/start opens it and session/resume
 * requires its session log to exist; otherwise the worker starts cold.
 */
export const CLI_RESUME: Record<string, { style: 'caller-minted' | 'captured'; flag: string }> = {
  'Claude Code': { style: 'caller-minted', flag: '--resume' },
  'Codex CLI': { style: 'captured', flag: 'resume' },
  'Muse Code': { style: 'caller-minted', flag: 'session/resume' },
  'Grok Build': { style: 'caller-minted', flag: '--resume' },
  Antigravity: { style: 'captured', flag: '--conversation' },
  Copilot: { style: 'captured', flag: 'session/load' },
};

/**
 * Adapters whose run has no vendor-native tools: their only tools are the
 * run's Octipus bridge, so a permission mode has nothing to act on — the
 * Octipus permission rules decide every call. Setting one is refused.
 */
export function validateCliPermissionMode(adapter: string, mode: string | undefined): void {
  if (mode && adapter === 'Muse Code') {
    throw new Error('Muse Code runs with Octipus tools only, so a CLI permission mode does not apply: Octipus\'s tool permissions decide every call. Clear the permission mode on this model.');
  }
}

export function canResume(adapterKey: string): boolean {
  return adapterKey in CLI_RESUME;
}

/** Only additive options may accompany the managed run's security and IO flags. Throws with a safe message. */
export function validateScopedExtraArgs(adapter: string, args: readonly string[]): void {
  const policy = SCOPED_EXTRA_ARGS[adapter];
  const reject = () => {
    // Do not echo argument values: operator configuration can contain secrets.
    const allowed = policy ? [...policy.flags, ...Object.keys(policy.values)].join(', ') : '';
    throw new Error(`Unsupported extraArgs for managed ${adapter}. Allowed options: ${allowed || 'none'}. Configure model, permissions and budgets through their dedicated settings.`);
  };
  if (!policy) { if (args.length) reject(); return; }
  for (let i = 0; i < args.length; i++) {
    const argument = args[i];
    if (policy.flags.includes(argument)) continue;
    const equals = argument.indexOf('=');
    const flag = equals < 0 ? argument : argument.slice(0, equals);
    const values = Object.hasOwn(policy.values, flag) ? policy.values[flag] : undefined;
    if (!values) reject();
    const value = equals < 0 ? args[++i] : argument.slice(equals + 1);
    if (!values?.includes(value)) reject();
  }
}

/** Provider-reported plan usage, distinct from locally recorded quota refusals. */
export type CliPlanUsage = {
  checkedAt: string;
  windows: Array<{ label: string; usedPercent: number; resetsAt?: string; at?: string }>;
  error?: string;
};
