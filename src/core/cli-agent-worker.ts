import { codexContextReader, codexRuntimeInfo } from './cli-runtime-info';
import { cliNativeToolsRefusal } from '@/security/egress-coverage';
import { createManagedTemporaryDirectory, type ManagedTemporaryDirectory } from './temporary-directory';
import { measureCliPayload } from './agent/cli-prompt-composition';
import { clearContextFill, recordContextFill } from './agent/prompt-budget';
import { takeStagedRootPrompt, recordAgentComposition, recordLatestComposition, withoutText, type StagedRootPrompt } from './agent/prompt-composition';
import { applySessionCliSettings, configuredCliEffort } from './agent/session-cli-settings';
import { agyIsolationError } from './agy-cli-runtime';
import { grokToolIsolationError } from './grok-cli-runtime';
import { environmentCredentialOptions } from '@/security/environment-credentials';
import { nativeCliEnvironment } from '@/security/environment-identity';
import { executionEnvironmentDescription, executionEnvironmentFor } from '@/security/execution-environments';
import { takeWarmSignal } from './swarm/leader-first';
import { runPermissionProfile } from '@/security/pipeline-permissions';
import { personalBuildCaches } from '@/security/build-caches';
import { redactedCommand } from '@/utils/command-log';
import { redactAgentDiagnostics } from '@/security/credential-redaction';
import { createAgentActivityTools } from './agent/activity-tools';
import { buildToolDiscoveryHandlers } from '@/tools/tool-discovery';
import { buildCodemodeHandler, compactCodemodeTools, CODEMODE_TOOL_NAME } from '@/tools/codemode';
import { getMCPBridge } from '@/mcp/bridge';
import { providerResetAt } from '@/core/errors/provider-recovery';
import { readSessionFile } from '@/core/session-files';
import type { CliImageAttachment } from './cli-adapters';
import { configuredCliBinary } from './cli-executable';
import { APPROVAL_DISCONNECT_REASON, APPROVAL_TIMEOUT_REASON, APPROVAL_UNFINISHED_REASON, approvalWaitReason } from './approval-wait';
import { inlineUiRepairMessage, storeInlineUiBlocks } from '@/core/inline-ui/extract';
import { recordInlineUiAction } from '@/core/inline-ui/turn-input';
import { VAULT_USAGE_GUIDANCE } from '@/core/agent/vault-guidance';
import { UNTRUSTED_CONTENT_GUIDANCE } from '@/security/untrusted-envelope';
import { usageContextOf } from '@/core/agent/context';
import { recordProviderUsage } from '@/models/providers/instrumented';
import { billableTokens } from '@/models/billable-tokens';
import { assertWindowsCmdLineFits, windowsShellQuote, windowsShellQuoter } from '@/models/providers/cli-provider';
import { randomUUID } from 'crypto';
import { v7 as uuidv7 } from 'uuid';
import { type ChildProcess, spawn } from 'child_process';
import { existsSync, mkdirSync, rmSync } from 'fs';
import { resolve as resolvePath } from 'path';
import { contentStorageOffFor } from '@/core/agent/audience';
import { recordAgentCompletion } from '@/core/agent-task-recorder';
import { agentRepository } from '@/db/repositories/agent-repository';
import { auditRepository } from '@/db/repositories/audit-repository';
import { messageRepository } from '@/db/repositories/message-repository';
import { sessionRepository } from '@/db/repositories/session-repository';
import { sessionGeneration, type SessionContext } from '@/db/schema/sessions';
import { WorkspaceFS } from '@/security/workspace-fs';
import type { CLIAgentConfig } from '@/db/schema/models';
import { cliQuotaKey, getQuotaTracker } from '@/models/quota-tracker';
import { agentLogger } from '@/utils/logger';
import { killProcessTree } from '@/utils/proc';
import type { AgentWorkerConfig, ToolHandler } from './agent-base';
import { BaseAgentWorker } from './agent-base';
import { CLIArgumentBuilder, CLIOutputParser, isCodexHookTrustWarning, discoverCodexMcpServers, disposeMuseHome, museProtocolStep, museSessionLogExists, museWorkspaceFor, prepareMuseHome, resolveCliMcpEntry, stableFirst, type CliRunConnection } from './cli-adapters';
import { writePromptDump } from './prompt-dumps';
import { childCliSessionKey, claimCliSession, cliSessionHolder, dropCliSession, fingerprintRun, loadCliSession, ownedResumeKey, releaseCliSessions, rootCliSessionKey, saveCliSession } from './cli-session-store';
import { canResume, CLI_RESUME } from '@/shared/cli-capabilities';
import { startCliToolBridge, type BridgeResult } from './cli-tool-bridge';
import { PIPELINE_SHELL_TIMEOUT_FLOOR_MS } from '@/tools/shell';

import { FILE_CHANGE_TOOLS, ToolApprovalNotGrantedError, ToolExecutor } from './tool-executor';
import { answerCliPermissionRequest } from './cli-permissions';
import { getPermissionManager } from '@/security/permissions';
import { observeFlow } from '@/security/flow-guard';
import { workPlanRepository } from '@/db/repositories/work-plan-repository';
import { formatWorkPlanContext } from './agent/work-plan-context';
import { ClassifiedError, FailoverReason, RecoveryAction } from './errors/classification';
import { isPlanMode } from './agent/plan-mode';
import { emptyCounters, mergeCounters, type SideEffectCounters } from './swarm/receipt';
import { BudgetExceededError } from './swarm/errors';
import { DetachedChildManager } from './agent-worker/detached-child-manager';
import { formatCollectedResults } from './swarm/collect-tool';
import { swarmNodeRepository } from './swarm/node-repository';
import { worktreeCwdOverride } from './swarm/worktree';
import { laneEnv } from './agent/lane-teardown';
import type { ChildResult, PendingChild } from './swarm/types';
import { getCLIToolConfig, resolveCliModelEntry } from './cli-agent-factory';
import { getSkillRegistry } from '@/skills/registry';
import { fetchActiveSkillIdsForTopic } from '@/skills/discovery';
import { type CliCredentialOwner, cliCredentialOwnerFor, cliEnvFor, cliSpaceEnv } from './cli-child-env';
import { openSpaceToolHome, type SpaceToolHome } from '@/security/space-tool-env';
import { getConfig } from '@/config';
import { isRootAgent } from './types';
import type { AgentContext, AgentMessage } from './types';
import { readSessionHistory, roomRequestOf, toContextMessage, withSessionConversation } from './session-history';
import { isRoomSession } from '@/db/repositories/session-kind';
import { VOLATILE_MARKER } from '@/models/providers/prompt-cache';
import { isLongTailHandler, TOOL_DISCOVERY_TOOL_ID } from './agent/tool-split';
import { canActInSession } from '@/core/rooms/access';
import { getRunContext } from '@/core/run-context';

/** Calls that block until delegated work settles. */
const DELEGATION_TOOLS: ReadonlySet<string> = new Set(['invoke_recipe', 'create_pipeline', 'spawn_child', 'escalate_to_other_lane', 'collect_children']);

/**
 * Whether this session's cwd is a directory someone ELSE owns — a dev-mode
 * `projectPath` — rather than the per-user workspace octipus materialises
 * lazily.
 *
 * It decides what a MISSING cwd means. Ours: routine, create it. Theirs: the
 * project has been moved, deleted or unmounted since the session was created
 * (`checkProjectPath` runs once, at creation, and never again), and creating it
 * would drop a write-enabled agent into an empty tree where it can report
 * success against no code at all.
 */
export function isBorrowedProjectDir(
  sessionContext: { devMode?: boolean; projectPath?: string } | undefined | null,
): boolean {
  return !!(sessionContext?.devMode && sessionContext.projectPath);
}

/**
 * CLIAgentWorker — spawns a CLI binary (Claude Code, Antigravity, Codex, Mistral Vibe, Muse Code)
 * as an autonomous sub-agent.
 */
/** Skill index per (user, role, CLI family): assignments change rarely, and the lookup must not delay a spawn. */
const SKILL_INDEX_TTL_MS = 60_000;
const skillIndexCache = new Map<string, { at: number; value?: string; ready: Promise<void> }>();

/**
 * A vendor's own "the prompt does not fit" failure: Claude's "Prompt is too
 * long", Codex's context_length_exceeded / "exceeds the context window".
 */
const PROMPT_TOO_LONG = /prompt is too long|context[_ ]length[_ ]exceeded|exceeds? the context window|maximum context length/i;

/**
 * Smallest context window, in tokens, among the models the resumable and
 * cold CLI vendors run (GLM 128k; Claude, Codex, Kimi and Gemini are larger).
 * A CLI row usually declares no window, so the worker's window is the install
 * default (32k), far below what the vendor really holds.
 */
const CLI_MIN_CONTEXT_TOKENS = 128_000;

/** Opens the summary `readSessionHistory` puts first when the session has a checkpoint. */
const CHECKPOINT_PREFIX = '[Conversation checkpoint]';

/**
 * The transcript parts a cold launch replays, held to `budgetChars`: the
 * checkpoint summary when there is one, then the newest parts that fit, with
 * a line saying how many were left out. Under budget, all of them.
 *
 * A root CLI conversation is never summarized by Octipus while its vendor
 * session lives (session-compaction skips it), so by the time that session is
 * lost — a changed fingerprint, a vendor that forgot it — the transcript can
 * be up to 400 rows. Replayed whole it can overflow the model outright.
 */
export function boundColdHistory(parts: readonly string[], budgetChars: number): string[] {
  const size = (part: string) => part.length + 2;
  if (parts.reduce((n, part) => n + size(part), 0) <= budgetChars) return [...parts];
  const head = parts[0]?.startsWith(CHECKPOINT_PREFIX) ? [parts[0]] : [];
  let room = budgetChars - head.reduce((n, part) => n + size(part), 0);
  const kept: string[] = [];
  for (let i = parts.length - 1; i >= head.length && size(parts[i]) <= room; i--) {
    kept.unshift(parts[i]);
    room -= size(parts[i]);
  }
  const omitted = parts.length - head.length - kept.length;
  return [...head, `[Octipus] ${omitted} earlier message${omitted === 1 ? ' of this conversation is' : 's of this conversation are'} left out here to fit the model's context.`, ...kept];
}

/** Octipus tools reached over the run-local MCP bridge, as the vendor CLIs name them. */
const CLI_BRIDGED_TOOL_RE = /^mcp__octipus(?:_run_[a-f0-9]+)?__|^octipus[_.]|^octipus_run_[a-f0-9]+\./;

export class CLIAgentWorker extends BaseAgentWorker {
  private systemMessages: string[] = [];
  private readonly toolExecutor: ToolExecutor;
  private connection?: CliRunConnection;
  private launchCleanup: (() => void) | undefined;
  private bridge?: Awaited<ReturnType<typeof startCliToolBridge>>;
  private pastParserCounters: SideEffectCounters | null = null;
  private readonly abortController = new AbortController();
  getAbortSignal(): AbortSignal { return this.abortController.signal; }
  private terminalEmitted = false;
  private runStartedAt = 0;
  private pausedMs = 0;
  private pauseStartedAt: number | null = null;
  private pauseReasons = new Set<string>();
  private approvalDeadline?: ReturnType<typeof setTimeout>;
  /** The permission request this worker is waiting on, named in the reason it gives up with. */
  private awaitedRequestId?: string;
  private endApprovalWait(reason: string): void {
    if (!this.pauseReasons.has('approval') || this.terminalEmitted || this.aborted) return;
    this.runError = approvalWaitReason(reason, this.awaitedRequestId);
    // Flush an explicit not-run result before terminating the CLI transport.
    if (reason === APPROVAL_TIMEOUT_REASON && this.bridge?.endApprovalWait(this.runError)) {
      this.context.status = 'failed';
      return;
    }
    this.stop();
  }
  private setPause(reason: string, on: boolean): void {
    if (on) this.pauseReasons.add(reason); else this.pauseReasons.delete(reason);
    if (this.pauseReasons.size && this.pauseStartedAt === null) this.pauseStartedAt = Date.now();
    if (!this.pauseReasons.size && this.pauseStartedAt !== null) {
      this.pausedMs += Date.now() - this.pauseStartedAt;
      this.pauseStartedAt = null;
    }
  }
  private elapsed(): number {
    return Date.now() - this.runStartedAt - this.pausedMs - (this.pauseStartedAt === null ? 0 : Date.now() - this.pauseStartedAt);
  }
  private bridgeErrors = new Map<string, boolean>();
  private steeringQueue: AgentMessage[] = [];
  // Codex exec has no live stdin. Tool presentation is not acknowledgement.
  private pendingCodexGuidance = new Map<string, AgentMessage>();
  private acceptingSteering = true;
  private isCodex(): boolean {
    const tool = getCLIToolConfig(this.context.model);
    return (tool?.adapter ?? tool?.name) === 'Codex CLI';
  }
  private pendingGuidanceCount(): number { return this.steeringQueue.length + this.pendingCodexGuidance.size; }
  canAcceptSteering(): boolean { return this.acceptingSteering && !this.aborted; }
  /**
   * Will guidance sent now reach THIS turn? A buffered CLI (bufferOutput:
   * Vibe, Antigravity) reads it only with a later Octipus tool response and
   * otherwise reports it unhandled at the end, so a user message is better
   * queued as the next turn (gateway send modes).
   */
  acceptsMidTurnSteering(): boolean { return this.canAcceptSteering() && getCLIToolConfig(this.context.model)?.bufferOutput !== true; }
  private liveGuidance = new Map<string, AgentMessage[]>();
  /**
   * Unacknowledged live guidance an Octipus tool response has already gone
   * back past. A vendor that reads queued input only at its turn end would
   * otherwise see every later collect_children interrupted at once, in a loop,
   * by guidance it already holds in its input stream.
   */
  private liveGuidancePassed = new Set<string>();
  private acceptsLiveGuidance = false;
  private activeBridgeCalls = 0;
  private liveTurnActive = false;
  /** Results still owed, including the previous turn when an older CLI queues input. */
  private liveResultsPending = 0;
  private liveTools = new Set<string>();
  private seenLiveTools = new Set<string>();
  private steeringInterrupt?: { requestId: string; acknowledged: boolean; cancellationReported?: boolean };
  private steeringInterruptTimer?: ReturnType<typeof setTimeout>;
  /**
   * True once THIS run is confirmed to resume a vendor session (Task 6) — the
   * vendor already holds every earlier turn, so buildPrompt() sends only the
   * run-context block and the newest user turn instead of re-flattening
   * `this.messages`.
   */
  private resuming = false;
  private generation = '';
  private commentaryDelivery: Promise<void> = Promise.resolve();
  private clearedAt?: string;
  private userCursor?: { id: string; createdAt: string };
  private resumeDelta: string[] = [];
  /** Where this run's own messages start in `this.messages`; before it is the loaded transcript. */
  private turnStart = 0;
  /**
   * Detached subagents not yet collected — the same manager the native worker
   * uses, so `spawn_child` can detach and `collect_children` works for a CLI.
   * Child-wait time is already excluded from the active clock by the
   * delegation pause around every collect (bridged or auto), so the manager's
   * own credit is a no-op here — crediting both would count the wait twice.
   */
  private detached = new DetachedChildManager(this.context.id, () => this.config.timeout, () => {},
    () => this.steeringQueue.length > 0 || [...this.liveGuidance.keys()].some(id => !this.liveGuidancePassed.has(id)));
  registerPendingChild(pc: PendingChild): void { this.detached.registerPendingChild(pc); }
  pendingDetachedCount(): number { return this.detached.count(); }
  listPendingDetached(): PendingChild[] { return this.detached.list(); }
  collectDetached(childId: string, timeoutMs: number): Promise<ChildResult | null> { return this.detached.collect(childId, timeoutMs); }
  collectAllDetached(timeoutMs: number, opts?: { wakeOnUserRequest?: boolean }): Promise<ChildResult[]> { return this.detached.collectAll(timeoutMs, opts); }

  /** User guidance stays with this worker; only its explicit tool call steers a child. */
  steer(message: AgentMessage): boolean {
    if (!this.canAcceptSteering()) return false;
    this.steeringQueue.push(message);
    this.config.maxIterations += 1;
    this.detached.interruptWaits();
    this.emit('thought', { type: 'steering_queued', delivery: this.acceptsLiveGuidance ? 'CLI input stream' : 'next Octipus tool response or follow-up turn' });
    // Wake Claude at the next completed tool boundary. Merely appending user
    // input can leave it queued until the vendor finishes the entire turn.
    this.wakeForGuidance();
    return true;
  }

  private wakeForGuidance(): void {
    const stdin = this.process?.stdin;
    if (!this.acceptsLiveGuidance || !stdin?.writable || stdin.writableEnded || this.aborted || !this.steeringQueue.length) return;
    if (this.activeBridgeCalls || this.liveTools.size || this.steeringInterrupt || this.liveGuidance.size || this.liveResultsPending > 1) return;
    if (!this.liveTurnActive) { this.submitLiveGuidance(); return; }
    const requestId = randomUUID();
    this.steeringInterrupt = { requestId, acknowledged: false };
    // Claude's documented streaming control protocol. Do not terminate the
    // process or cancel detached children, and never interrupt a running tool.
    stdin.write(JSON.stringify({ type: 'control_request', request_id: requestId, request: { subtype: 'interrupt' } }) + '\n');
    this.emit('thought', { type: 'steering_wakeup', delivery: 'CLI interrupt at tool boundary' });
    // Older CLI builds may not implement interrupts. Preserve live delivery
    // and the unacknowledged-input fallback instead of hanging the worker.
    this.steeringInterruptTimer = setTimeout(() => {
      const failed = this.failUnacknowledgedCancellation('interrupt acknowledgement timed out');
      this.steeringInterrupt = undefined;
      this.steeringInterruptTimer = undefined;
      if (failed) return;
      this.emit('observation', { type: 'warning', message: 'CLI did not finish the steering interrupt within 30 seconds; submitting guidance through its input stream.' });
      this.submitLiveGuidance();
    }, 30_000);
  }

  /** An otherwise unexplained cancellation is safe only after our interrupt is acknowledged. */
  private failUnacknowledgedCancellation(reason: string): boolean {
    if (!this.steeringInterrupt?.cancellationReported || this.steeringInterrupt.acknowledged) return false;
    this.runError ??= `Claude Code failed during execution: ${reason}; queued steering was not delivered`;
    this.acceptsLiveGuidance = false;
    this.process?.stdin?.end();
    return true;
  }

  private finishSteeringInterrupt(): void {
    if (!this.steeringInterrupt?.acknowledged || this.liveTurnActive) return;
    clearTimeout(this.steeringInterruptTimer);
    this.steeringInterruptTimer = undefined;
    this.steeringInterrupt = undefined;
    this.submitLiveGuidance();
  }

  private submitLiveGuidance(): void {
    const stdin = this.process?.stdin;
    if (!this.acceptsLiveGuidance || !stdin?.writable || stdin.writableEnded || this.aborted) return;
    const guidance = this.steeringQueue.splice(0);
    if (!guidance.length) return;
    // One user turn per queued batch: replay acknowledges input, not completion.
    // Separate turns could acknowledge together, then the first result would
    // close stdin before the next turn's permission exchange.
    const uuid = randomUUID();
    this.liveGuidance.set(uuid, guidance);
    this.liveResultsPending++;
    this.liveTurnActive = true;
    const restore = () => {
      if (this.liveGuidance.delete(uuid)) {
        this.liveGuidancePassed.delete(uuid);
        this.liveResultsPending--;
        this.liveTurnActive = this.liveResultsPending > 0;
        this.steeringQueue.unshift(...guidance);
      }
    };
    try {
      stdin.write(JSON.stringify({ type: 'user', uuid, message: { role: 'user', content: guidance.map(message => message.content).join('\n\n') } }) + '\n', err => {
        if (!err) return;
        agentLogger.warn({ agentId: this.context.id, err }, 'Live guidance could not be written to the CLI input stream; queued for the next tool response instead');
        restore();
      });
      this.emit('thought', { type: 'steering_submitted', delivery: 'CLI input stream', id: uuid, count: guidance.length });
    } catch (err) {
      agentLogger.warn({ agentId: this.context.id, err }, 'Live guidance could not be written to the CLI input stream; queued for the next tool response instead');
      restore();
    }
  }

  /**
   * The skills assigned to this agent's role (skill_topic_assignments) as an
   * index (name + one line; bodies via get_skill). A CLI applies only the
   * skills it loads natively, so without this it never looked at Octipus ones.
   * Spawned children already carry the spawner's index; skills the CLI loads
   * itself are left out.
   * For an adapter that resumes its vendor session the index is part of the
   * session's fingerprint and of the first run's recorded prompt, so it is
   * awaited: a 300 ms race that missed on turn 1 (cold cache) and hit on turn 2
   * changed the fingerprint and threw the vendor conversation away. The wait
   * is two indexed queries (the registry scans the skill dirs at boot,
   * src/index.ts). Elsewhere it is optional context and never holds the spawn
   * back more than 300 ms.
   */
  private async cliSkillIndex(): Promise<string> {
    if (this.systemMessages.some(message => message.includes('Available skills (call `get_skill`'))) return '';
    const tool = getCLIToolConfig(this.context.model);
    const adapter = tool?.adapter ?? tool?.name;
    const native = adapter === 'Claude Code' ? 'external:claude-user:' : adapter === 'Codex CLI' ? 'external:codex-' : null;
    const role = this.context.role;
    const key = `${this.context.userId}|${role}|${native}`;
    let entry = skillIndexCache.get(key);
    if (!entry || Date.now() - entry.at > SKILL_INDEX_TTL_MS) {
      const previous = entry?.value;
      const pending: { at: number; value?: string; ready: Promise<void> } = { at: Date.now(), ready: Promise.resolve() };
      pending.ready = (async () => {
        const registry = getSkillRegistry();
        const ids = [...new Set(await fetchActiveSkillIdsForTopic(role))].filter(id => !native || !id.startsWith(native));
        const index = await registry.buildPromptSummary(ids, this.context.userId);
        pending.value = index && `${index}
When a task matches one of these skills, load it with get_skill before starting and follow it.`;
      })().catch(err => {
        // A failed refresh keeps serving the last index rather than dropping
        // it for a TTL: the index is fingerprinted, so a blip would otherwise
        // restart every resumable vendor conversation of this role cold.
        pending.value = previous ?? '';
        agentLogger.warn({ err, agentId: this.context.id, kept: previous !== undefined }, 'CLI skill index refresh failed');
      });
      // A stale value keeps serving until the refresh lands.
      if (entry?.value !== undefined && pending.value === undefined) void pending.ready.then(() => skillIndexCache.set(key, pending));
      else skillIndexCache.set(key, pending);
      entry = entry?.value !== undefined ? entry : pending;
    }
    if (entry.value === undefined) {
      if (adapter && canResume(adapter)) await entry.ready;
      else {
        let timer: NodeJS.Timeout | undefined;
        await Promise.race([entry.ready, new Promise<void>(resolve => { timer = setTimeout(resolve, 300); })]);
        clearTimeout(timer);
      }
    }
    return entry.value ?? '';
  }

  private async controlContext(): Promise<string> {
    const state = await workPlanRepository.read(this.context.sessionId, this.context.userId);
    // Streaming guidance remains queued until Claude acknowledges a real user
    // message. A JSON context attachment alone must not consume the wake-up.
    const permissionRun = await runPermissionProfile(this.context);
    const newlyPresented = this.acceptsLiveGuidance ? [...this.steeringQueue] : this.steeringQueue.splice(0);
    if (!this.acceptsLiveGuidance) this.messages.push(...newlyPresented);
    if (this.isCodex()) for (const message of newlyPresented) this.pendingCodexGuidance.set(randomUUID(), message);
    const guidance = this.isCodex() ? [...this.pendingCodexGuidance.values()] : newlyPresented;
    if (newlyPresented.length && !this.acceptsLiveGuidance) this.emit('thought', {
      type: this.isCodex() ? 'steering_presented' : 'steering_delivered', delivery: 'CLI context', count: newlyPresented.length,
    });
    return JSON.stringify({
      ...(permissionRun ? { pipelineApproval: { pipelineId: permissionRun.pipeline.id, approvedAt: (permissionRun.pipeline.metadata?.permissionProfile as { approvedAt?: string })?.approvedAt,
        executionScope: permissionRun.profile.executionScope,
        repositories: [permissionRun.profile.repoPath, ...permissionRun.profile.repoPaths],
        ...(permissionRun.profile.executionScope === 'run' ? {
          commandListRequired: false,
          note: 'The owner approved shell work for this entire run, including new scripts, remote deployment, cleanup, verification and network/credential use. No command list or new per-command consent is required inside the approved repository scope. Historical refusals under the previous profile are not current decisions: use the current permission check and actual execution result. Existing DENY rules, filesystem and shared-workspace restrictions still apply.',
        } : { commandListRequired: true, commands: permissionRun.profile.commands.map(redactedCommand), note: 'This is a legacy command-scoped profile. Use the listed commands for remote verification; transport/output-only verification variants retain the same fixed target. Other commands still need consent.' }) } } : {}),
      agentId: this.context.id, sessionId: this.context.sessionId,
      workspaceId: this.context.workspaceId, planMode: this.connection?.planMode ?? false,
      executionEnvironment: executionEnvironmentDescription(this.context),
      approvalSurface: { attended: this.context.attended === true, background: this.context.attended !== true, ownerInbox: executionEnvironmentFor(this.context)?.background === 'ask', note: 'The current environment policy is authoritative. An earlier no-approval-channel refusal does not describe a newly configured environment.' },
      shellCapabilities: { hostServices: executionEnvironmentFor(this.context)?.hostServices ?? this.context.metadata?.hostServices === true,
        androidDevices: executionEnvironmentFor(this.context) ? 'Device checks run on the selected machine/account. Trusted host mode sees that account’s host ADB server and devices; isolated mode needs its network/host-services grant. Check adb devices -l there before claiming a phone is unavailable. Profile grants follow children.' : 'Installed Android SDK tools are mounted read-only. For device tests, registered shell calls need network:true to reach the host ADB server on localhost:5037; approved hostServices grants this automatically and also exposes USB devices. Check adb devices -l in the testing runtime before declaring a device unavailable. USB access retains host OS permissions; a phone may still need authorization on its screen. Child agents do not inherit hostServices.',
        browserCache: 'Shared host browser runtimes are mounted read-only independently of hostServices; compatible revisions must already be installed.',
        docker: 'Use permitted dedicated docker tools for host containers; compose_project provides repository-scoped local lifecycle when available. Remote stacks require approved SSH shell commands.',
        note: executionEnvironmentFor(this.context) ? 'Registered shell commands follow executionEnvironment above. Host runs use the OS account; sandbox runs require isolation; SSH runs use the remote machine. API connections have separate service targets.' : 'Registered shell commands use the Octipus sandbox. Without approved hostServices a missing Docker socket describes that sandbox, not the host. Native vendor CLI Bash may have different host access. A root context does not inherit child pipeline approval; inspect that pipeline status for its scope.' },
      workPlan: formatWorkPlanContext(state), guidance: guidance.map(m => m.content),
      ...(this.isCodex() ? { guidanceItems: [...this.pendingCodexGuidance].map(([id, message]) => ({ id, content: message.content })) } : {}),
      // Child-waiting notices go out passively here, on the next Octipus tool
      // response, not as steering: they must not interrupt the CLI's turn or
      // read as user text, and stay withdrawable until this point.
      ...((notices => notices.length ? { childNotices: notices } : {})(this.detached.takeNotices())),
      ...(this.detached.count() > 0 ? {
        detachedChildren: this.detached.list().map(pc => ({ childId: pc.childId, topic: pc.topic, runningMs: Date.now() - pc.startedAt })),
        detachedChildrenNote: 'Call collect_children before your final answer to receive their results; otherwise the run collects them for you.',
      } : {}),
      guidanceDelivery: this.isCodex()
        ? 'These are pending owner/session instructions. Briefly answer questions or acknowledge a scope/authorization change in user-visible commentary before continuing affected work. After applying each instruction or reporting its blocker, call get_cli_run_context with acknowledgeGuidanceIds containing its id. A completed CLI turn does not acknowledge guidance. Acknowledgement is receipt, not proof of completion. Pending plan feedback must be acknowledged through update_work_plan.'
        : 'Review this guidance before further affected work. Pending feedback must be acknowledged through update_work_plan.',
    });
  }

  private availableBridgeTools(): ToolHandler[] {
    return [...this.toolExecutor.getTools().values()].filter(tool =>
      !this.toolExecutor.toolsDisabled || tool.name === 'get_work_plan' || tool.name === 'update_work_plan' || tool.name === 'get_cli_run_context');
  }

  private advertisedBridgeTools(): ToolHandler[] {
    const tools = this.availableBridgeTools();
    const advertisement = this.config.toolAdvertisement;
    if (this.config.codemode && tools.some(tool => tool.name === CODEMODE_TOOL_NAME)) return compactCodemodeTools(tools, advertisement?.mode === 'lazy');
    return advertisement?.mode === 'lazy' ? tools.filter(t => !isLongTailHandler(t, advertisement.coreToolIds)) : tools;
  }

  private async executeBridgedTool(name: string, args: Record<string, unknown>): Promise<BridgeResult> {
    this.activeBridgeCalls++;
    const id = randomUUID();
    const delegation = DELEGATION_TOOLS.has(name) || this.toolExecutor.getTools().get(name)?.final === true;
    if (delegation) this.setPause('delegation', true);
    // A collect answer can be lost without the bridge noticing: a CLI that
    // timed the call out may drop it without closing the socket, so the write
    // succeeds and `undelivered` never fires. With nothing pending, re-send the
    // last settled batch once instead of reporting nothing to collect.
    const resent = name === 'collect_children' && this.detached.count() === 0 ? this.detached.redeliverLast() : 0;
    try {
      let messages: AgentMessage[];
      try {
        messages = await this.toolExecutor.handleToolCalls([{ id, name, arguments: args }]);
      } catch (error) {
        // Executor throws are terminal (approval cancellation or final-tool failure).
        // Preserve an existing user cancellation instead of reclassifying it.
        if (!this.aborted) {
          this.runError = error instanceof Error ? error.message : String(error);
          if (error instanceof ToolApprovalNotGrantedError || this.runError.startsWith(`Permission denied for "${name}": the approval was not granted `)) {
            // Reject queued calls immediately, but flush the approval refusal
            // before stop() kills the subprocess. Other faults stay private.
            this.context.status = 'failed';
            return { isError: true, content: [{ type: 'text', text: this.runError }] };
          }
          this.stop();
        }
        throw error;
      }
      const isError = this.bridgeErrors.get(id) ?? false;
      let contextText: string;
      try { contextText = `Octipus run context: ${await this.controlContext()}`; }
      catch (error) {
        agentLogger.warn({ error, agentId: this.context.id }, 'CLI context refresh failed after tool execution');
        contextText = 'Tool execution finished. Run context refresh is temporarily unavailable; use get_cli_run_context before further affected work.';
      }
      return { content: [
        ...(this.isCodex() ? [{ type: 'text' as const, text: contextText }] : []),
        ...messages.map(m => ({ type: 'text' as const, text: m.content })),
        ...(resent ? [{ type: 'text' as const, text: `[Octipus] Nothing was pending, so these ${resent} result(s) are from your previous collect_children call, re-sent in case its response did not reach you.` }] : []),
        ...(!this.isCodex() ? [{ type: 'text' as const, text: contextText }] : []),
      ], isError };
    } finally {
      this.activeBridgeCalls--; this.bridgeErrors.delete(id); if (delegation) this.setPause('delegation', false);
      for (const uuid of this.liveGuidance.keys()) this.liveGuidancePassed.add(uuid);
    }
  }

  private process: ChildProcess | null = null;
  private aborted = false;
  private argBuilder = new CLIArgumentBuilder();
  /**
   * Running total of tokens reported by the CLI provider across all turns.
   * Populated from `CLIOutputParser.onTokenUsage`. Without this, swarm nodes
   * on CLI-backed models record `usedTokens = 0` because the base class
   * returns 0 for `getTotalTokens()`.
   */
  private totalTokens = 0;
  /** Spend proxy: fresh input + paid cache writes + output; cache reads excluded. See `getBillableTokens`. */
  private billableTokensUsed = 0;
  /**
   * Set by the token-usage callback when the CLI subprocess crosses its
   * `maxTokenBudget`. The base `AgentWorker` does this synchronously before
   * each LLM call; CLI workers can't intercept inter-turn calls, so the next
   * best gate is the token-usage report — when it crosses the cap, we kill
   * the subprocess and surface `BudgetExceededError` from `executeCLI()`.
   */
  private budgetExceeded = false;
  /**
   * Why the subprocess was stopped, when it wasn't a plain user/parent abort.
   * Set by the hard-timeout path so `run()` can surface "timed out" instead of
   * the default "aborted by user" (which downstream maps to "action denied").
   */
  private abortReason: string | null = null;
  /**
   * Set to true on the child's 'exit' event. `ChildProcess.killed` only means
   * a signal was *sent* (true the instant SIGTERM leaves), so the SIGKILL
   * escalation keyed off it could never fire — a SIGTERM-ignoring CLI leaked
   * (C7). Liveness is now this flag / `kill(pid, 0)`.
   */
  private processExited = false;
  /**
   * Failure reason reported by the CLI itself (Claude error_max_turns /
   * is_error, codex turn.failed / error). The close handler rejects with this
   * so an error run surfaces as failed, never a soft success (C3).
   */
  private executionDiagnostics: { providerStartedAt: string | null; credentialSource: 'operator_cli' | 'personal_cli'; credentialOwnerId: string | null; quotaProvider: string; exitCode?: number | null; signal?: string | null } | null = null;
  getExecutionDiagnostics() { return this.executionDiagnostics ? { ...this.executionDiagnostics } : null; }
  private runError: string | null = null;
  private accountingModelName: string | undefined;
  /** Whose CLI login this run uses — null for the install's own (§8.5). Set by getCLISettings. */
  private credentialOwner: CliCredentialOwner | null = null;
  /**
   * Cleanup for the parent AbortSignal listener. Symmetric with `AgentWorker`
   * (Swarm Phase 2): when an ancestor aborts, the cascade reaches the CLI
   * worker too — it triggers `stop()` which kills the subprocess.
   */
  private parentSignalCleanup: (() => void) | null = null;
  /** Stream parser for the current run — owns the side-effect tally. */
  private parser: CLIOutputParser | null = null;

  constructor(
    context: AgentContext,
    config: AgentWorkerConfig,
    opts?: { parentSignal?: AbortSignal },
  ) {
    super(context, config);
    this.toolExecutor = new ToolExecutor(context, (type, data) => {
      if (type === 'observation' && data && typeof data === 'object' && 'results' in data) {
        for (const result of (data as { results: Array<{ toolCallId: string; error?: string }> }).results) {
          this.bridgeErrors.set(result.toolCallId, !!result.error);
        }
      }
      this.emit(type, data);
    }, undefined, this.abortController.signal);
    this.toolExecutor.remoteHarness = true;
    if (config.codemode) {
      // Same executor as a native worker (src/tools/codemode.ts): the script's
      // calls run through this worker's ToolExecutor, so they pass the same
      // permission, approval and protection checks as a bridged call.
      const executor = this.toolExecutor;
      this.toolExecutor.registerTool(buildCodemodeHandler({
        tools: () => Array.from(executor.getTools().values()),
        routedTools: () => getMCPBridge().getScriptTools(),
        call: (call) => executor.runNestedCall(call),
        signal: this.abortController.signal,
      }));
    }
    this.registerTool({ name: 'get_cli_run_context', description: 'Read the current Octipus plan, feedback and new user guidance. Check before further work and before your final answer.',
      parameters: { type: 'object', properties: this.isCodex() ? {
        acknowledgeGuidanceIds: { type: 'array', items: { type: 'string' }, description: 'IDs of owner guidance handled or explicitly reported as blocked.' },
      } : {} }, execute: async args => {
        const ids = args.acknowledgeGuidanceIds;
        if (ids !== undefined) {
          if (!this.isCodex() || !Array.isArray(ids) || ids.some(id => typeof id !== 'string' || !this.pendingCodexGuidance.has(id))) {
            throw new Error('Unknown guidance acknowledgement; read current guidance before acknowledging it.');
          }
          for (const id of ids) this.pendingCodexGuidance.delete(id);
          if (ids.length) this.emit('thought', { type: 'steering_acknowledged', count: ids.length });
        }
        return this.controlContext();
      } });

    if (opts?.parentSignal) {
      const parent = opts.parentSignal;
      if (parent.aborted) {
        this.aborted = true;
        this.abortController.abort('Parent already stopped');
        // Already aborted at construction — fire on next tick so the caller
        // has a chance to wire onEvent handlers before the abort lands.
        queueMicrotask(() => this.stop());
      } else {
        const onAbort = () => this.stop();
        parent.addEventListener('abort', onAbort, { once: true });
        this.parentSignalCleanup = () => parent.removeEventListener('abort', onAbort);
      }
    }
  }

  /** Return the running token count reported by the underlying CLI provider. */
  override getTotalTokens(): number {
    return this.totalTokens;
  }

  /** Spend proxy: fresh input + paid cache writes + output. Budget gates compare this, not `getTotalTokens`. */
  override getBillableTokens(): number {
    return this.billableTokensUsed;
  }

  /**
   * Side-effect counters for this run. A CLI writes files in its own process,
   * so octipus has no `ToolExecutor` tally here — the parsed output stream is
   * the only ground truth, and `CLIOutputParser` counts it. Stays `null` (=
   * unknown, NOT zero) when the run never produced a recognized stream, so an
   * evidence gate treats it as "no evidence" rather than "wrote nothing".
   */
  override getSideEffectCounters(): import('./swarm/receipt').SideEffectCounters | null {
    const parsed = this.parser?.getSideEffectCounters() ?? null;
    const native = this.toolExecutor.getSideEffectCounters();
    const observed = parsed || this.pastParserCounters;
    if (!observed && native.toolCalls === 0 && native.permissionDenials === 0 && native.toolErrors === 0) return null;
    return mergeCounters(mergeCounters(this.pastParserCounters ?? emptyCounters(), parsed ?? emptyCounters()), native);
  }

  /** Expose the same registered handlers through the run-scoped bridge. */
  registerTool(tool: ToolHandler): void { this.toolExecutor.registerTool(tool); }

  registerTools(tools: ToolHandler[]): void { this.toolExecutor.registerTools(tools); }

  getToolInventory(): { advertised: ToolHandler[]; registered: ToolHandler[] } {
    return { advertised: this.advertisedBridgeTools(), registered: this.availableBridgeTools() };
  }

  /** Active run time, so `AgentManager.list()` shows a duration while a CLI runs. */
  override getElapsedMs(): number { return this.runStartedAt ? this.elapsed() : 0; }

  addSystemMessage(content: string): void {
    this.systemMessages.push(content);
    this.messages.push({ role: 'system', content, timestamp: new Date() });
  }

  async addUserMessage(content: string): Promise<void> {
    this.messages.push({ role: 'user', content, timestamp: new Date() });
    // Only persist for the root agent — sub-workers use handleMessage for
    // persistence — and never in a room, where the member's post is the
    // request's one user row (§6.3).
    if (isRootAgent(this.context) && !this.context.metadata?.room) {
      // A brief the service composed (the plan run) is not the owner's words.
      const synthetic = getRunContext()?.syntheticUserMessage;
      // Sent from an interactive answer (a suggestion's chip, a view's answer), as on the API root.
      const provenance = getRunContext()?.inlineUiProvenance;
      const inlineUiAction = getRunContext()?.inlineUiAction;
      const row = await messageRepository.create({
        sessionId: this.context.sessionId,
        role: 'user',
        content,
        agentId: this.context.id,
        metadata: {
          trigger: this.context.trigger, ...(synthetic ? { synthetic } : {}),
          ...(provenance ? { inlineUiProvenance: { id: provenance } } : {}),
          ...(inlineUiAction ? { inlineUiAction: inlineUiAction.record } : {}),
        },
      }, this.generation);
      if (inlineUiAction) await recordInlineUiAction(this.context.sessionId, inlineUiAction);
      this.userCursor = row.id ? { id: row.id, createdAt: row.createdAt.toISOString() } : undefined;
      await sessionRepository.incrementMessageCount(this.context.sessionId);
    }
  }

  private async fetchHistory(): Promise<AgentMessage[]> {
    if (!isRootAgent(this.context)) return [];
    const history = await readSessionHistory(this.context.sessionId, { room: roomRequestOf(this.context) });
    this.generation = history.generation;
    this.clearedAt = history.session?.context?.clearedAt;
    return history.messages;
  }

  async loadHistory(): Promise<void> {
    this.messages = await this.fetchHistory();
    agentLogger.debug(
      { agentId: this.context.id, messageCount: this.messages.length },
      'CLI agent history loaded',
    );
  }

  override isSettling(): boolean {
    return super.isSettling() || this.toolExecutor.isExecuting();
  }

  async run(userMessage?: string): Promise<string> {
    // A vendor CLI shares no provider prefix with its siblings: a fan-out it
    // leads lets them start now (`leader-first.ts`).
    takeWarmSignal()?.();
    this.activeRuns++;
    try {
      return await (isRootAgent(this.context)
        ? withSessionConversation(this.context.sessionId, async () => {
          const system = this.messages.filter(m => m.role === 'system');
          this.messages = [...await this.fetchHistory(), ...system];
          return this.runInternal(userMessage);
        })
        : this.runInternal(userMessage));
    } finally {
      this.activeRuns--;
      if (this.activeRuns === 0) releaseCliSessions(this.context.id);
    }
  }

  private async runInternal(userMessage?: string): Promise<string> {
    let permissionCleanup: () => void = () => {};
    try {
    if (this.aborted) throw new Error('Agent was aborted before starting');
    this.turnStart = this.messages.length;
    if (userMessage) {
      await this.addUserMessage(userMessage);
    }

    if (this.aborted) throw new Error('Agent was aborted before starting');
    this.runStartedAt = Date.now();
    this.partialOutput = '';
    permissionCleanup = getPermissionManager().onWaitStateChange((agentId, waiting, requestId) => {
      if (agentId !== this.context.id) return;
      this.awaitedRequestId = waiting ? requestId : undefined;
      this.setPause('approval', waiting);
      this.bridge?.setApprovalWaiting(waiting);
      clearTimeout(this.approvalDeadline);
      this.approvalDeadline = undefined;
      if (waiting) {
        this.emit('thought', { type: 'blocked_progress', reason: 'waiting for approval', blockedForMs: 0 });
        // Human approvals remain mandatory. A CLI subprocess cannot retain a
        // serialized tool call indefinitely while its MCP client gives up.
        this.approvalDeadline = setTimeout(() => this.endApprovalWait(APPROVAL_TIMEOUT_REASON), 5 * 60_000);
      }

    });
    this.context.status = 'running';
    this.emit('status_change', { status: 'running' });

      const session = await sessionRepository.findById(this.context.sessionId);
      if (this.aborted) throw new Error('Agent was aborted before bridge startup');
      if (!session || !(await canActInSession(session, this.context.userId, 'requester'))) throw new Error('CLI session ownership mismatch');
      // A child never loads root history, so it takes the generation once per
      // run, here: its cold retries and merge turns reuse it, and a /clear
      // mid-run then rejects its save like any stale root write.
      if (!isRootAgent(this.context)) this.generation = sessionGeneration(session.context as SessionContext | undefined);
      // Full-advertisement CLI workers need the same callable discovery tools
      // promised by their prompt as lazy workers. Derive from authorized tools.
      for (const handler of createAgentActivityTools()) {
        if (!this.toolExecutor.getTools().has(handler.name)) this.registerTool(handler);
      }
      const registered = [...this.toolExecutor.getTools().values()];
      for (const handler of buildToolDiscoveryHandlers(registered)) {
        if (!this.toolExecutor.getTools().has(handler.name)) this.registerTool(handler);
      }
      this.bridge = await startCliToolBridge({
        tools: () => this.availableBridgeTools(),
        registered: name => this.toolExecutor.getTools().has(name),
        blocked: name => this.toolExecutor.isToolBlocked(name),
        advertisedTools: () => this.advertisedBridgeTools(),
        active: () => this.context.status === 'running' && !this.aborted,
        execute: (name, args) => this.executeBridgedTool(name, args),
        abandoned: () => this.endApprovalWait(APPROVAL_DISCONNECT_REASON),
        delivered: () => {
          if (this.runError && !this.aborted) this.stop();
          else queueMicrotask(() => this.wakeForGuidance());
        },
        unqueued: new Set(['get_cli_run_context', 'get_work_plan']),
        longWait: DELEGATION_TOOLS,
        toolTimeoutFloorMs: typeof this.context.metadata?.pipelineId === 'string' ? PIPELINE_SHELL_TIMEOUT_FLOOR_MS : undefined,
        undelivered: name => {
          if (name !== 'collect_children') return;
          const restored = this.detached.redeliverLast();
          if (restored) agentLogger.warn({ agentId: this.context.id, restored }, 'collect_children response undelivered; results kept for the next collect');
        },
      });
      if (this.aborted) throw new Error('Agent was aborted during bridge startup');
      // Names the bridge for the vendor (Codex's MCP namespace, every Octipus
      // tool's name prefix). As stable as the vendor conversation it serves:
      // the root's is the session's; a keyed child's is its resume key, since
      // a child is a new agent each spawn and an agent-id name renamed every
      // tool between two runs of one resumed thread — a changed tool list at
      // the head of the prompt, and earlier calls naming tools that were gone.
      const resumeKey = this.context.metadata?.resumeKey;
      this.connection = { url: this.bridge.url, key: this.bridge.key,
        conversationId: isRootAgent(this.context) ? this.context.sessionId
          : typeof resumeKey === 'string' && resumeKey ? `${this.context.sessionId}::${resumeKey}` : this.context.id,
        planMode: isPlanMode(session.context as { planMode?: boolean }), maxIterations: this.config.maxIterations };
      const helper = resolveCliMcpEntry().replace(/index\.js$/, 'agent-bridge-client.js');
      const quote = (value: string) => "'" + value.replaceAll("'", "'\"'\"'") + "'";
      // Custom CLI prompts may bypass role composition; give them the same vault workflow
      // and the same reading of the untrusted envelope around bridged tool results.
      if (!this.systemMessages.some(message => message.includes(UNTRUSTED_CONTENT_GUIDANCE))) {
        this.addSystemMessage(UNTRUSTED_CONTENT_GUIDANCE);
      }
      if (!this.systemMessages.some(message => message.includes(VAULT_USAGE_GUIDANCE))) {
        this.addSystemMessage(VAULT_USAGE_GUIDANCE);
      }
      // request_user_approval is a root tool: a child told to call it looked
      // for a tool it does not have. Its own tool approvals reach the user
      // anyway (and its parent learns it is waiting), so say that instead.
      const userDecisionGuidance = this.toolExecutor.getTools().has('request_user_approval')
        ? 'Use request_user_approval when a user decision is required'
        : 'Tool calls that need approval are put to the user automatically; any other decision you need from the user, state it in your final answer';
      this.addSystemMessage(`You are connected to your Octipus run through the octipus MCP server. Its tools are your actual registered Octipus tools, including skills, plans and delegation when allowed. Use these tools for Octipus work.
` +
        `Communication: work quietly. Public intermediate text from the root agent is shown in the user's chat. Write only when there is a meaningful finding, blocker or change of direction; skip routine narration, heartbeats and tool-by-tool summaries. Do not repeat the same update in text and send_status_update. ${userDecisionGuidance}, and give a concise final answer when finished.
` +
        `Tool selection: use available dedicated tools before shell equivalents. For reading, searching and editing files, use your CLI's native file tools or the corresponding Octipus tools; do not substitute shell commands or Python scripts when a suitable tool is available. Use the shell for builds, tests, git and system commands that need it. Explicit user instructions take precedence.
` +
        `Public unauthenticated curl GET/HEAD reads and package installation (including pip inside test containers) may run directly. For other external service or MCP access, use list_tools and describe_tool to find a suitable registered integration, then call_discovered_tool with its name and arguments. Do not create or reuse curl, Python or other shell clients when a suitable integration tool is available. Tools omitted from the initial tool list may still be discoverable. If no suitable tool exists or it is technically unavailable, use an allowed fallback and briefly state the reason; a permission denial is not technical unavailability.
` +
        `Use TMPDIR/TEMP or the language runtime temporary-directory API for disposable test data. Host commands and CLI invocations receive private scratch directories, cleaned after their processes exit; sandbox temporary storage is also isolated. Put reusable virtual environments, cross-command files and deliverables inside the project/workspace. Hardcoded host /tmp paths may be unavailable in a sandbox; do not escalate permissions just to inspect them.\n` +
        `Call get_cli_run_context before working and before the final answer. Every Octipus tool response also includes fresh plan feedback and queued user guidance. Respect permissions and do not bypass a refused Octipus tool through vendor tools.
` +
        `Use native MCP calls when supported. Only if your CLI lacks MCP support or loading this MCP server actually fails, use its terminal tool to run the bridge helper: ${quote(process.execPath)} ${quote(helper)} tools; or ${quote(process.execPath)} ${quote(helper)} call <tool-name> '<JSON arguments>'. Quote arguments safely. Credentials are supplied by the parent environment; never print them.
` +
        `Use list_tools and describe_tool to discover authorized Octipus tools, then call_discovered_tool with their name and arguments. mcp_list_tools discovers external MCP servers; an empty external-server list does not mean the parent Octipus MCP connection is unavailable. For failed or already-collected child execution history use get_agent_activity.
` +
        (this.toolExecutor.getTools().has(CODEMODE_TOOL_NAME)
          ? `Ordinary Octipus tool schemas are intentionally omitted from your initial tool list. Use codemode for single calls as well as batches: searchTools(query) finds tools, describeTool(name) gives their signatures, and tools.<name>(args) calls them. Only print the results you need. Coordination tools remain directly available. MCP servers listed as (codemode) are reached only from codemode scripts.
`
          : '') +
        `Delegate only through Octipus spawn_child and collect_children. Your CLI's native subagents are disabled: they live inside this CLI process, and background work is lost when the process exits.`);
      const skillIndex = await this.cliSkillIndex();
      if (skillIndex) this.addSystemMessage(skillIndex);
      this.messages.push({ role: 'user', content: `Octipus run context: ${await this.controlContext()}`, timestamp: new Date() });
      let result = await this.executeCLI();
      const checkLateFeedback = async () => {
        if (!this.toolExecutor.getTools().has('update_work_plan')) return;
        try {
          const latest = await workPlanRepository.read(this.context.sessionId, this.context.userId);
          if (latest.current?.feedback.some(f => f.status === 'pending')) {
            this.steeringQueue.push({ role: 'user', content: 'New plan feedback arrived. Read the current plan and handle pending feedback before finalizing.', timestamp: new Date() });
          }
        } catch (err) {
          // Feedback stays pending in the plan record; do not fail a finished run over a read outage.
          agentLogger.warn({ err, agentId: this.context.id }, 'Late plan feedback check failed');
        }
      };
      const buffered = getCLIToolConfig(this.context.model)?.bufferOutput === true;
      await checkLateFeedback();
      if (!this.aborted && this.detached.count() > 0) result = await this.settleDetachedChildren(result, buffered);
      // A plain CLI has no mid-turn input protocol. If guidance arrived after
      // its last bridge call, run a bounded follow-up instead of silently losing it.
      let followups = 0;
      while (!this.aborted && this.pendingGuidanceCount() > 0 && !buffered && followups < 2 && this.iteration < this.config.maxIterations) {
        followups++;
        this.messages.push({ role: 'assistant', content: result, timestamp: new Date() });
        const guidanceContext = await this.controlContext();
        this.messages.push({ role: 'user', content: `New guidance: ${guidanceContext}\nReconcile this guidance with completed effects. Apply only outstanding instructions or report their blocker; do not repeat completed actions.`, timestamp: new Date() });
        result = await this.executeCLI();
        if (!this.aborted) {
          // A completed subprocess is not evidence that Codex handled its
          // guidance. Only its explicit acknowledgement consumes those ids.
          this.emit('thought', { type: 'steering_followup_completed', pending: this.pendingGuidanceCount() });
        }
        if (!this.aborted && this.detached.count() > 0) result = await this.settleDetachedChildren(result, buffered);
        await checkLateFeedback();
      }
      if (!this.aborted && this.pendingGuidanceCount() > 0) {
        // Keep the completed work; say plainly what was not applied. Plan feedback
        // stays pending in the durable record; steering text is already in the
        // session history, so the next message carries it.
        const pending = this.pendingGuidanceCount();
        const reason = buffered ? 'this CLI reports only at completion' : this.iteration >= this.config.maxIterations ? 'the turn budget is exhausted' : 'the follow-up limit was reached';
        this.emit('thought', { type: 'guidance_pending', count: pending, reason });
        result += `\n\n[Octipus] ${pending} guidance/feedback item${pending === 1 ? '' : 's'} ${pending === 1 ? 'remains' : 'remain'} unhandled at the end of this turn because ${reason}. Send another message to continue with it.`;
      }

      this.acceptingSteering = false;
      if (this.aborted) throw new Error(this.runError ?? this.abortReason ?? `Agent aborted: ${(this.context.metadata?.interruption as { reason?: string } | undefined)?.reason ?? 'unknown cause'}`);

      if (this.pauseReasons.has('approval')) throw new Error(approvalWaitReason(APPROVAL_UNFINISHED_REASON, this.awaitedRequestId));

      if (isRootAgent(this.context)) {
        const repair = this.context.metadata?.inlineUiOffered === true
          ? await inlineUiRepairMessage(result) : null;
        if (repair && this.iteration < this.config.maxIterations) {
          this.messages.push({ role: 'assistant', content: result, timestamp: new Date() });
          this.messages.push({ role: 'user', content: repair, timestamp: new Date() });
          result = await this.executeCLI();
          if (this.aborted) throw new Error(this.runError ?? this.abortReason ?? `Agent aborted: ${(this.context.metadata?.interruption as { reason?: string } | undefined)?.reason ?? 'unknown cause'}`);
        }
        result = (await storeInlineUiBlocks(result, {
          sessionId: this.context.sessionId, agentId: this.context.id,
          requesterId: this.context.userId, contentStorageOff: contentStorageOffFor(this.context),
        })).text;
      }

      this.context.status = 'completed';
      this.context.completedAt = new Date();
      this.emit('status_change', { status: 'completed' });
      this.emit('complete', { result });
      this.terminalEmitted = true;

      const durationMs = Date.now() - this.context.createdAt.getTime();
      await auditRepository.logAgentCompleted(
        this.context.userId, this.context.sessionId, this.context.id,
        { durationMs, iterations: this.iteration, model: this.context.model, role: this.context.role },
      ).catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'Failed to audit CLI completion'));

      await agentRepository.updateStatus(this.context.id, {
        status: 'completed',
        pendingGuidanceCount: this.pendingGuidanceCount(),
        iterations: this.iteration,
        totalTokens: this.totalTokens,
        billableTokens: this.billableTokensUsed,
        durationMs,
      }).catch(err => agentLogger.error({ err, agentId: this.context.id }, 'Failed to persist agent completion'));

      // Record completion to task_state (Phase B of memory-redesign).
      // Fire-and-forget — never block on recording failures.
      recordAgentCompletion({
        agentId: this.context.id,
        sessionId: this.context.sessionId,
        userId: this.context.userId,
        workspaceId: this.context.workspaceId ?? null,
        swarmNodeId: this.context.id,
        role: this.context.role,
        root: isRootAgent(this.context),
        topic: this.context.topic,
        output: result,
      }).catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'Failed to record agent completion'));

      return result;
    } catch (error) {
      // Mirror the native worker: abort the cascade, then clear the pending map.
      this.abortController.abort((error as Error).message || 'parent failed');
      this.detached.cancelAll((error as Error).message || 'parent failed');
      const wasStopped = this.aborted && !this.abortReason && !this.runError && !this.budgetExceeded;
      const status = wasStopped ? 'stopped' : 'failed';
      this.context.status = status;
      this.context.completedAt = new Date();
      if (!this.terminalEmitted) {
        this.emit('status_change', { status });
        if (wasStopped) this.emit('complete', { result: 'Agent stopped', stopped: true });
        else this.emit('error', { error: (error as Error).message });
        this.terminalEmitted = true;
      }
      const durationMs = Date.now() - this.context.createdAt.getTime();
      if (!wasStopped) await auditRepository.logAgentFailed(
        this.context.userId, this.context.sessionId, this.context.id,
        { error: (error as Error).message, iteration: this.iteration, model: this.context.model, role: this.context.role },
      ).catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'Failed to audit CLI failure'));
      await agentRepository.updateStatus(this.context.id, {
        status, pendingGuidanceCount: this.pendingGuidanceCount(), iterations: this.iteration, durationMs, totalTokens: this.totalTokens,
        billableTokens: this.billableTokensUsed,
        error: wasStopped ? undefined : (error as Error).message,
      }).catch(err => agentLogger.error({ err, agentId: this.context.id }, 'Failed to persist CLI terminal status'));

      throw error;
    } finally {
      this.acceptingSteering = false;
      await this.commentaryDelivery;
      clearTimeout(this.approvalDeadline);
      permissionCleanup();
      this.launchCleanup?.();
      this.launchCleanup = undefined;
      this.abortController.abort('CLI run ended');
      getPermissionManager().cancelWaits(this.context.id);
      this.parentSignalCleanup?.();
      this.parentSignalCleanup = null;
      if (this.bridge) {
        try { await this.bridge.close(); }
        catch (err) { agentLogger.error({ err, agentId: this.context.id }, 'CLI bridge cleanup failed'); }
        this.bridge = undefined;
      }
      this.connection = undefined;
    }
  }

  stop(reason = 'worker_cleanup_or_disconnect'): void {
    this.markStopped(reason);
    if (this.terminalEmitted) return;
    this.aborted = true;
    // A resume key is freed once the vendor process has EXITED (its 'exit'
    // handler), never while it may still be writing the session through the
    // SIGTERM grace period. With no live process, nothing can still write it.
    if (!this.process || this.processExited) releaseCliSessions(this.context.id);
    this.abortController.abort('CLI agent stopped');
    this.detached.cancelAll('CLI agent stopped');
    getPermissionManager().cancelWaits(this.context.id);
    if (this.parentSignalCleanup) {
      this.parentSignalCleanup();
      this.parentSignalCleanup = null;
    }
    if (this.process && !this.processExited) {
      const proc = this.process;
      const pid = proc.pid;

      // Give the child a moment to flush its final result/turn.completed line
      // before we tear the streams down — otherwise a clean SIGTERM loses the
      // last event and the abort resolves as a soft success (low item). We do
      // NOT destroy stdout here; the close handler drains lineBuffer.
      try { proc.stdin?.destroy(); } catch { /* ignore */ }

      if (process.platform === 'win32' && pid) {
        // On Windows, SIGTERM doesn't work for shell:true processes (cmd.exe wraps child).
        // taskkill /F /T kills the entire process tree.
        killProcessTree(pid, proc);
      } else {
        proc.kill('SIGTERM');
        setTimeout(() => {
          // Escalate only if the process is genuinely still alive. `killed`
          // just means a signal was sent; probe the real pid instead (C7).
          if (!this.processExited && pid && isProcessAlive(pid)) {
            try { proc.kill('SIGKILL'); } catch { /* already dead */ }
          }
        }, 5000);
      }
    }
    this.context.status = 'stopped';
    this.context.completedAt = new Date();
    if (!this.terminalEmitted && !this.abortReason && !this.runError && !this.budgetExceeded) {
      this.emit('status_change', { status: 'stopped' });
      this.emit('complete', { result: 'Agent stopped', stopped: true });
      this.terminalEmitted = true;
    }
    agentLogger.info({ agentId: this.context.id }, 'CLI agent stopped');
  }

  // ── Private implementation ────────────────────────────────────────

  /**
   * Same safety net as the native worker: a CLI that finished without
   * collect_children still gets its children's results. One bounded merge
   * turn when the adapter streams and there is ample budget left (a merge
   * that tripped the shared iteration or wall limit would call stop() and
   * turn a fully collected answer into a failed run); otherwise the
   * formatted results are appended. Children still pending afterwards are
   * cancelled.
   */
  private async settleDetachedChildren(result: string, buffered: boolean): Promise<string> {
    const autoTimeoutMs = this.detached.computeAutoCollectTimeoutMs();
    agentLogger.warn({ agentId: this.context.id, pending: this.detached.count(), autoTimeoutMs }, 'Auto-collecting detached children left by the CLI before finalizing');
    this.setPause('delegation', true);
    let collected: ChildResult[] = [];
    try { collected = await this.collectAllDetached(autoTimeoutMs); } finally { this.setPause('delegation', false); }
    for (const r of collected) if (r.status !== 'timeout') swarmNodeRepository.markCollected(r.nodeId).catch(err => {
      // The orphan reaper settles the node later; say why it has to.
      agentLogger.warn({ agentId: this.context.id, nodeId: r.nodeId, err }, 'Could not mark an auto-collected child as collected');
    });
    if (this.steeringQueue.length > 0 && !this.aborted) {
      this.messages.push({ role: 'assistant', content: result, timestamp: new Date() });
      this.messages.push({ role: 'user', content: `Collection interrupted by new guidance. Children remain running; decide whether to steer_child or handle the change after collecting.\n${formatCollectedResults(collected)}\n${await this.controlContext()}`, timestamp: new Date() });
      result = await this.executeCLI();
      return this.detached.count() > 0 ? this.settleDetachedChildren(result, buffered) : result;
    }
    if (collected.length > 0) {
      const block = formatCollectedResults(collected);
      const remainingMs = this.config.timeout - this.elapsed();
      const canMerge = !this.aborted && !buffered && this.iteration + 1 < this.config.maxIterations
        && remainingMs > Math.max(60_000, this.config.timeout * 0.2);
      let merged = '';
      if (canMerge) {
        this.messages.push({ role: 'assistant', content: result, timestamp: new Date() });
        this.messages.push({ role: 'user', content: `Your detached subagents reported. Write ONE unified final answer for the user that merges these results — deduplicate, do not label per child, and say so if they disagree. An entry marked running has not finished: say that rather than inventing its conclusion.\n${block}`, timestamp: new Date() });
        try { merged = await this.executeCLI(); }
        catch (err) { agentLogger.warn({ err, agentId: this.context.id }, 'Merge turn for detached results failed; appending them instead'); }
      }
      result = merged.trim() ? merged : `${result}\n\n[Octipus] ${collected.length} detached subagent${collected.length === 1 ? '' : 's'} reported after this CLI's last Octipus tool call; the results were not merged into the answer above:\n${block}`;
    }
    if (this.detached.count() > 0) {
      agentLogger.warn({ agentId: this.context.id, pending: this.detached.count() }, 'Cancelling detached children still pending at CLI completion');
      this.detached.cancelAll('parent completed without collecting all children');
    }
    return result;
  }

  /**
   * Build the conversation prompt (user + assistant messages only).
   * System messages are handled separately via buildSystemPrompt().
   */
  private buildPrompt(historyBudgetChars = Infinity): string {
    // The vendor session already holds every earlier turn. Re-sending them
    // would pay for the same history twice — once in our prompt and again in
    // the vendor's own replay — which is the whole cost this change removes.
    if (this.resuming) {
      const runContextBlock = this.messages.find(m => m.role === 'user' && m.content.startsWith('Octipus run context:'))?.content;
      const currentUserMessage = [...this.messages].reverse().find(m => m.role === 'user' && !m.content.startsWith('Octipus run context:'))?.content;
      // Turns another provider answered since are held to the same budget.
      return [...boundColdHistory(this.resumeDelta, historyBudgetChars), runContextBlock, currentUserMessage].filter(Boolean).join('\n\n');
    }

    // System messages are excluded — they go through buildSystemPrompt().
    const flatten = (messages: AgentMessage[]) => messages.flatMap(msg =>
      msg.role === 'user' ? [msg.content] : msg.role === 'assistant' ? [`[Octipus] ${msg.content}`] : []);
    // The earlier transcript is held to the budget; this turn's own messages
    // (the request, the run context, follow-ups) are always sent whole.
    const history = boundColdHistory(flatten(this.messages.slice(0, this.turnStart)), historyBudgetChars);
    return [...history, ...flatten(this.messages.slice(this.turnStart))].join('\n\n');
  }

  /**
   * Characters of earlier transcript a cold launch replays: half the model's
   * window at 3 characters a token, as the native worker budgets it, and never
   * less than the smallest window a CLI vendor runs. A retry after the vendor
   * said the prompt was too long gets a quarter of that.
   */
  private coldHistoryBudgetChars(tightened?: boolean): number {
    const chars = Math.floor(Math.max(this.config.contextWindowSize, CLI_MIN_CONTEXT_TOKENS) * 3 * 0.5);
    return tightened ? Math.floor(chars / 4) : chars;
  }

  /**
   * Build the system instruction from all system messages.
   * This is passed separately to CLI tools (--append-system-prompt for Claude,
   * stdin for Gemini) so it's treated as authoritative context rather than
   * user-level prompt text.
   */
  private buildSystemPrompt(): string | null {
    const systemParts: string[] = [];
    for (const msg of this.messages) {
      if (msg.role === 'system') {
        systemParts.push(msg.content);
      }
    }
    if (systemParts.length === 0) return null;
    return stableFirst(systemParts).join('\n\n');
  }

  private stagedComposition?: StagedRootPrompt;

  private async getCLISettings(): Promise<CLIAgentConfig> {
    // The row this agent was resolved to (`modelName`), never another user's
    // personal row reached by modelId (§8.1).
    const model = await resolveCliModelEntry(this.context.model, { modelName: this.context.modelName, userId: this.context.userId });
    this.accountingModelName = model?.name;
    // An install login serves only someone the install's models are for
    // (install-access.ts); the turn's usage context carries its funding.
    const { assertRowServesCall } = await import('@/models/providers/instrumented');
    await assertRowServesCall(model ?? null, { userId: this.context.userId, funding: this.context.funding }, this.context.sponsor?.userId);
    // A CLI agent is a vendor's harness: never for level 3-4 content
    // (core/protection/routing.ts).
    const { assertMayLeave } = await import('@/core/protection/routing');
    await assertMayLeave(model ?? { provider: 'cli', modelId: this.context.model, endpoint: null, metadata: null }, this.context.sessionId, 'cli');
    this.credentialOwner = await cliCredentialOwnerFor(model, this.context.userId);
    const session = await sessionRepository.findById(this.context.sessionId);
    const tool = getCLIToolConfig(this.context.model);
    const settings = applySessionCliSettings(model?.metadata?.cliAgent ?? {}, session?.context?.cliOverrides ?? [], {
      modelName: model?.name ?? '', topic: this.context.topic, role: this.context.role, adapter: tool?.adapter ?? tool?.name ?? '',
    });
    return settings;
  }

  private async executeCLI(opts?: { forceCold?: boolean; tightened?: boolean }): Promise<string> {
    const toolConfig = getCLIToolConfig(this.context.model);
    if (!toolConfig) {
      throw new Error(`No CLI tool config found for model: ${this.context.model}`);
    }
    // Vendor-native tools run inside the CLI, out of the egress policy's reach.
    const nativeRefusal = cliNativeToolsRefusal(toolConfig.octipusToolsOnly === true);
    if (nativeRefusal) throw new Error(nativeRefusal);

    // The row's settings and credential owner first: the quota key is per owner.
    const settings = await this.getCLISettings();
    const quotaKey = cliQuotaKey(toolConfig.quotaProvider, this.credentialOwner);
    this.executionDiagnostics = { providerStartedAt: null, credentialSource: this.credentialOwner ? 'personal_cli' : 'operator_cli',
      credentialOwnerId: this.credentialOwner?.userId ?? null, quotaProvider: toolConfig.quotaProvider };

    // Check quota
    const quotaTracker = getQuotaTracker();
    const quota = await quotaTracker.getStatus(quotaKey);
    if (quota.exhausted) {
      throw new ClassifiedError({ reason: FailoverReason.QUOTA_EXHAUSTED, recovery: RecoveryAction.FALLBACK_PROVIDER,
        providerHint: toolConfig.quotaProvider,
        message: `Quota exhausted for ${toolConfig.name}. Resets at ${quota.resetsAt?.toISOString() || 'unknown'}` });
    }
    // Dollar spend budgets, before the CLI process starts. Subscription CLIs
    // log zero or estimated cost, so they rarely move the needle themselves,
    // but a budget paused by API spend must stop them too. A failing check
    // (DB hiccup) does not block the run, as in agent-worker.
    try {
      const { checkSpend } = await import('@/security/spend-budgets');
      await checkSpend({
        userId: this.context.userId, role: this.context.role, workspaceId: this.context.workspaceId, sessionId: this.context.sessionId,
        funding: this.context.funding, spaceId: this.context.space?.workspaceId ?? null,
      });
    } catch (err) {
      if (err instanceof Error && err.name === 'SpendBudgetExceededError') throw err;
      agentLogger.debug({ err }, 'spend budget check unavailable (not blocking)');
    }

    const systemPrompt = this.buildSystemPrompt();
    // Adapter family for arg-building + output parsing (defaults to name);
    // vendor CLIs on the claude binary set adapter='Claude Code'.
    const adapterKey = toolConfig.adapter ?? toolConfig.name;

    agentLogger.info(
      { agentId: this.context.id, tool: toolConfig.name, model: this.context.model },
      'Spawning CLI sub-agent',
    );
    this.emit('thought', { model: this.context.model, tool: toolConfig.name, status: 'spawning' });

    const startTime = Date.now();

    // Resolve cwd through the SHARED resolver, which already encodes the rule
    // this block used to reimplement: a dev-mode session with a `projectPath`
    // runs inside that project, everyone else gets their own nested workspace.
    //
    // The hand-rolled version used the FLAT `workspace.rootPath`, two levels
    // above `<root>/users/<uid>/workspaces/default/files` — so a CLI agent
    // wrote outside the user's workspace, where neither the file browser, the
    // Changes tab, nor the pipeline evidence gate's snapshot looks. A CLI stage
    // could therefore build the whole deliverable and be failed for changing
    // nothing. (`WorkspaceFS.forSession`'s own doc says it mirrors this
    // function; it was written with the fix and this side never caught up —
    // the same divergence the shell tool's default cwd had.)
    //
    // Fail loud (C12) is preserved on both counts: never fall back to
    // process.cwd(), since a write-enabled CLI agent inside the octipus server
    // repo could corrupt it — and never invent a dev-mode project directory
    // that has gone missing (see below).
    let workspaceCwd: string;
    const images: CliImageAttachment[] = [];
    {
      const session = await sessionRepository.findById(this.context.sessionId);
      if (!session) {
        throw new Error(`CLI agent cwd resolution failed: no session ${this.context.sessionId}`);
      }
      const attachmentFs = WorkspaceFS.forSession(session, { space: this.context.space ?? null });
      workspaceCwd = resolvePath(attachmentFs.root);
      const imagePaths = this.context.metadata.imageAttachments;
      if (imagePaths !== undefined) {
        if (!Array.isArray(imagePaths) || !imagePaths.every(path => typeof path === 'string')) throw new Error('Invalid image attachment paths');
        for (const path of imagePaths) {
          const image = await readSessionFile(attachmentFs, path);
          if (image.type !== 'image') throw new Error(`Original image attachment is unavailable or too large: ${path}`);
          if (!['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(image.mimeType)) throw new Error(`Unsupported CLI image format: ${image.mimeType}`);
          images.push({ path: image.path, mimeType: image.mimeType, data: image.dataUrl.slice(image.dataUrl.indexOf(',') + 1) });
        }
        if (images.length && !this.connection) throw new Error('Image attachments require a connected CLI run');
      }

      if (!existsSync(workspaceCwd)) {
        // Whether a missing directory is routine or alarming depends on WHOSE
        // it is, so the two cases are kept apart deliberately.
        //
        // A dev-mode `projectPath` is a directory someone else owns. It is
        // checked once, when the session is created (`checkProjectPath`), and
        // never again — so by the time a later turn runs it may have been
        // deleted, renamed or unmounted. Creating it would spawn a
        // write-enabled agent into an EMPTY tree and let it report success
        // against no code at all, with nothing saying the project had gone.
        // That is the same class of silent-success this whole session's work is
        // about, so it stays fail-loud.
        //
        // A per-user workspace, by contrast, is ours and is materialised
        // lazily: "not there yet" is the normal first-run state.
        if (isBorrowedProjectDir(session.context as import('@/db/schema/sessions').SessionContext | undefined)) {
          throw new Error(
            `CLI agent cwd does not exist: ${workspaceCwd}. This session is pinned to a dev-mode ` +
              `project path; it was present when the session was created, so it has since been ` +
              `moved, deleted or unmounted. Refusing to run an agent in an empty directory.`,
          );
        }
        mkdirSync(workspaceCwd, { recursive: true });
      }
    }
    // Swarm worktree isolation: the spawner created this child a git worktree
    // of the project (see `swarm/worktree.ts`). Resolved AFTER the session
    // checks above so a vanished project still fails loud, and accepted only
    // when it names an existing directory under the worktrees root.
    const worktreeCwd = worktreeCwdOverride(this.context.metadata as Record<string, unknown> | undefined);
    if (worktreeCwd) {
      workspaceCwd = worktreeCwd;
    } else if (this.context.metadata?.worktreePath !== undefined) {
      agentLogger.warn(
        { agentId: this.context.id, worktreePath: this.context.metadata.worktreePath },
        'CLI agent: ignoring worktreePath outside the worktrees root — using the shared tree',
      );
    }

    // Vendor CLI session reuse — always on for adapters the shared
    // capability table marks resumable (never a hardcoded adapter check
    // here). `forceCold` is a recovery retry's own flag (the stored vendor
    // session is gone, or the prompt was too long): the retry never loads the
    // stored record, so it starts — and records — a fresh vendor conversation,
    // and the close handler's recovery branches check the flag so a retry can
    // never trigger another one.
    const providerEnv = await toolConfig.buildEnv?.(settings);
    // Roots continue one vendor session per octipus session. A child only
    // resumes when its spawner gave it an explicit `resumeKey` (parent scope,
    // role, task), and never while another live agent holds the same key —
    // that one starts cold rather than share a vendor conversation.
    const root = isRootAgent(this.context);
    let storeKey: string | undefined;
    // The credential owner is part of the store key and the fingerprint
    // (§8.5): a vendor session started on one person's subscription is never
    // resumed on another's, or on the install's.
    const credentialOwnerId = this.credentialOwner?.userId;
    // Never in a room (§6.4): a vendor session would carry one requester's
    // conversation into the next requester's turn; each room turn starts
    // cold from the fenced transcript.
    // Interactive answers also reuse the vendor session. Its transcript may
    // retain widget source; Octipus's own history still stores widget markers.
    if (canResume(adapterKey) && !(await isRoomSession(this.context.sessionId))) {
      const childResumeKey = root ? undefined : this.context.metadata?.resumeKey;
      if (root) storeKey = rootCliSessionKey(adapterKey, credentialOwnerId);
      else if (typeof childResumeKey === 'string' && childResumeKey) {
        const key = childCliSessionKey(adapterKey, ownedResumeKey(childResumeKey, credentialOwnerId));
        if (claimCliSession(this.context.sessionId, key, this.context.id)) storeKey = key;
        else agentLogger.info({ agentId: this.context.id, resumeKey: childResumeKey }, 'CLI resume key held by a running agent — starting cold');
      }
    }
    const reuseSessions = !!storeKey;
    // A stopped child has released its key (see stop()), and a retry may
    // already hold it: its late save must not overwrite the new holder's.
    const ownsStoreKey = () => {
      if (!reuseSessions) return false;
      if (root) return true;
      // Released on exit when stopped, so a turn-limit/budget/timeout stop still
      // records its id and cursor — unless a retry has taken the key since.
      const holder = cliSessionHolder(this.context.sessionId, storeKey!);
      return holder === undefined || holder === this.context.id;
    };
    let resume: { id: string; isFirstRun: boolean } | undefined;
    let fingerprint: string | undefined;
    // What the vendor conversation held before this run, if it is resumed.
    let previouslyAcknowledged: { id: string; createdAt: string } | undefined;
    if (reuseSessions) {
      const model = (settings.sessionModelOverride ? settings.model : undefined) || (adapterKey === 'Claude Code' ? process.env.CLAUDE_MODEL : adapterKey === 'Codex CLI' ? process.env.CODEX_MODEL
        : adapterKey === 'Antigravity' ? process.env.ANTIGRAVITY_MODEL || process.env.GEMINI_MODEL : adapterKey === 'Muse Code' ? process.env.MUSE_MODEL : undefined) || settings.model;
      // Permission and plan mode are not fingerprinted: every invocation passes
      // them again, a resumed one too (Claude `--permission-mode`, Codex
      // `-c sandbox_mode`), and the plan directive rides in the volatile tail.
      // Fingerprinting them threw the vendor conversation away on each plan
      // toggle — the moment its explored context matters most.
      const run = { model, workingDirectory: workspaceCwd };
      // The file-changing tools are left out for the same reason: plan mode and
      // a withheld-writes space turn refuse (root) or strip (worker) exactly
      // these, and the bridge lists
      // the live tool set to the vendor on every invocation anyway.
      const tools = [...this.toolExecutor.getTools().values()].filter(tool => !FILE_CHANGE_TOOLS.has(tool.name));
      // Everything before VOLATILE_MARKER. For a keyed child that is its role
      // prompt, critical rules and guidance (the spawner puts the brief- and
      // session-selected skills after the marker), plus the stable worker
      // guidance; a resumed run re-sends the tail, as for roots.
      const instructions = this.systemMessages.map(part => part.split(VOLATILE_MARKER)[0]).join('\n\n');
      // A child's lazy core set and its discovery tools follow its brief, so it
      // is fingerprinted by tool ids without them rather than full schemas.
      const toolIdentity = root
        ? tools.map(tool => [tool.name, tool.description, tool.parameters]).sort((a, b) => String(a[0]).localeCompare(String(b[0])))
        : [this.context.role, [...new Set(tools.filter(tool => tool.toolId !== TOOL_DISCOVERY_TOOL_ID).map(tool => tool.toolId ?? tool.name))].sort()];
      fingerprint = fingerprintRun({ ...run, providerIdentity: JSON.stringify([this.context.model, toolConfig.name, settings.effort ? [...(settings.extraArgs ?? []), `effort:${settings.effort}`] : settings.extraArgs, providerEnv, toolIdentity, credentialOwnerId ?? null]), instructions });
      let existing = opts?.forceCold ? null : await loadCliSession(this.context.sessionId, storeKey!, fingerprint);
      // This metadata-only tool extension does not change the vendor conversation.
      // Accept exactly the previous schema fingerprint; other tool/prompt changes still reset.
      if (!existing && !opts?.forceCold && root && this.isCodex()) {
        const legacyTools = tools.map(tool => [tool.name, tool.description,
          tool.name === 'get_cli_run_context' ? { type: 'object', properties: {} } : tool.parameters])
          .sort((a, b) => String(a[0]).localeCompare(String(b[0])));
        const legacyFingerprint = fingerprintRun({ ...run, providerIdentity: JSON.stringify([this.context.model, toolConfig.name, settings.effort ? [...(settings.extraArgs ?? []), `effort:${settings.effort}`] : settings.extraArgs, providerEnv, legacyTools, credentialOwnerId ?? null]), instructions });
        existing = await loadCliSession(this.context.sessionId, storeKey!, legacyFingerprint);
      }
      // A muse session muse no longer holds would fail the resume
      // (`sessionNotFound`): start cold instead.
      if (existing && adapterKey === 'Muse Code' && !museSessionLogExists(existing.id, cliEnvFor(this.credentialOwner, toolConfig))) {
        agentLogger.warn({ agentId: this.context.id, id: existing.id }, 'Muse Code session log is gone — starting cold');
        existing = null;
      }
      // A root record without a cursor was never shown to hold the
      // conversation: a first run that died after the vendor named its thread
      // and before it answered. Its thread may hold nothing, and a resume sends
      // no history, so start cold instead. (Children carry no cursor at all.)
      if (root && existing && !existing.acknowledged) existing = null;
      previouslyAcknowledged = existing?.acknowledged;
      this.resumeDelta = existing?.acknowledged
        ? (await messageRepository.findContextMessages(this.context.sessionId, this.clearedAt, existing.acknowledged, this.generation))
          .filter(row => row.id !== this.userCursor?.id)
          .map(row => `[${row.role}] ${toContextMessage(row).content}`)
        : [];
      // Style comes from the shared table, never an adapter-name comparison —
      // a future caller-minted adapter must fall into the minted branch
      // automatically, not silently land in the captured one and never resume.
      if (CLI_RESUME[adapterKey].style === 'caller-minted') {
        // The caller mints the id itself, so the first run declares it too —
        // no window in which a resumable run has no id.
        // UUIDv7: muse's session protocol takes no other; any UUID suits Claude.
        resume = { id: existing?.id ?? uuidv7(), isFirstRun: !existing };
      } else {
        // Captured style: the id comes from the CLI's own output
        // (onVendorSession below). The first run still participates in
        // reuse — an empty id with isFirstRun=true tells the arg builder to
        // drop --ephemeral so THIS run can be resumed later — it just has
        // nothing to resume yet.
        resume = { id: existing?.id ?? '', isFirstRun: !existing };
      }
    }

    // Recovery opens a new persistent conversation and cannot retry recursively.
    this.resuming = !!resume && !resume.isFirstRun;
    const prompt = this.buildPrompt(this.coldHistoryBudgetChars(opts?.tightened));
    // Stable parts first, volatile tails last (`stableFirst`). A resumed run
    // re-sends only the tails: the stable parts — the role or root prompt and
    // the vault, bridge and skill-index blocks — are in the vendor's first-run
    // snapshot and fingerprinted.
    const systemParts = stableFirst(this.systemMessages);
    const resumedSystem = this.resuming ? systemParts.filter(part => VOLATILE_MARKER.test(part)) : undefined;

    this.launchCleanup?.();
    this.launchCleanup = undefined;
    // Async vendor discovery stays out of the synchronous arg builder (event-loop safe).
    // A space run needs the bridge: its adapter's space mode routes native
    // tools through Octipus's decision path over it (CLI_SPACE_MODES).
    if (this.context.space && !this.connection) throw new Error('A CLI model in a shared space needs the Octipus bridge, which did not start');
    // A personal row runs in the same locked mode (§8.4), which needs the bridge too.
    if (this.credentialOwner && !this.connection) throw new Error('A personal CLI model needs the Octipus bridge, which did not start');
    // Discovery reads the config.toml the run will read: the owner's CODEX_HOME for a personal row.
    const codexMcpServers = this.connection && adapterKey === 'Codex CLI' ? await discoverCodexMcpServers(workspaceCwd, cliEnvFor(this.credentialOwner, toolConfig)) : undefined;
    const buildCaches = this.context.space ? undefined : personalBuildCaches();
    // Muse: a per-run config whose only tools are this bridge's (`prepareMuseHome`).
    const museEnv = adapterKey === 'Muse Code' ? cliEnvFor(this.credentialOwner, toolConfig) : undefined;
    let muse: CliRunConnection['muse'];
    if (this.connection && this.bridge && museEnv) {
      const workspace = museWorkspaceFor(workspaceCwd);
      muse = { workspace, home: await prepareMuseHome({ workspace, tools: this.bridge.toolNames(), env: museEnv }) };
    }
    let built: ReturnType<CLIArgumentBuilder['build']>;
    try {
      built = this.argBuilder.build(adapterKey, toolConfig.name === 'Mistral Vibe' && systemPrompt ? `${systemPrompt}\n\n${prompt}` : prompt, settings, resumedSystem ?? systemParts, resumedSystem ? resumedSystem.join('\n\n') : systemPrompt, Math.max(0, this.config.maxTokenBudget - this.billableTokensUsed), this.context.id, this.connection ? { ...this.connection, images, workingDirectory: workspaceCwd, writableRuntimePaths: buildCaches?.paths, codexMcpServers, muse, shellGuard: getConfig().agent?.cliShellGuard !== false, maxIterations: Math.max(1, this.config.maxIterations - this.iteration), space: !!this.context.space, personal: !!this.credentialOwner } : undefined, resume);
    } catch (err) {
      if (muse) disposeMuseHome(muse.home, museEnv);
      throw err;
    }
    const { args, stdinPrompt, useShell } = built;
    this.stagedComposition ??= takeStagedRootPrompt(this.context.id);
    const configuredModel = (settings.sessionModelOverride ? settings.model : undefined)
      || (adapterKey === 'Codex CLI' ? process.env.CODEX_MODEL : adapterKey === 'Claude Code' ? process.env.CLAUDE_MODEL
        : adapterKey === 'Muse Code' ? process.env.MUSE_MODEL : adapterKey === 'Antigravity' ? process.env.ANTIGRAVITY_MODEL || process.env.GEMINI_MODEL : undefined)
      || settings.model || providerEnv?.ANTHROPIC_MODEL;
    const cliRun = { adapter: toolConfig.name, ...(configuredModel ? { model: configuredModel } : {}), effort: configuredCliEffort(settings, adapterKey), resumed: this.resuming };
    this.context.metadata.cliRun = cliRun;
    const composition = measureCliPayload({ staged: this.stagedComposition, system: resumedSystem ? resumedSystem.join('\n\n') : systemPrompt ?? '', prompt,
      tools: this.advertisedBridgeTools(), role: this.context.role, model: configuredModel ?? this.context.model, resumed: this.resuming });
    recordAgentComposition(this.context.id, composition);
    await agentRepository.mergeMetadata(this.context.id, { promptComposition: withoutText(composition), cliRun }).catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'CLI prompt sizes could not be saved'));
    if (isRootAgent(this.context)) {
      recordLatestComposition(this.context.sessionId, { agentId: this.context.id, messageId: this.userCursor?.id, composition });
      // Payload sizes exclude retained CLI history; wait for vendor telemetry.
      clearContextFill(this.context.sessionId);
      if (this.userCursor?.id) await messageRepository.mergeMetadata(this.userCursor.id, this.context.id, { promptComposition: withoutText(composition) }).catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'CLI turn sizes could not be saved'));
    }

    this.launchCleanup = () => {
      if (muse) disposeMuseHome(muse.home, museEnv);
      const configIndex = args.indexOf('--mcp-config');
      // Windows writes the system prompt to a temp file (command-line length cap).
      const sysFileIndex = args.indexOf('--append-system-prompt-file');
      const paths = [...(built.cleanupPaths ?? []), built.env?.VIBE_HOME, ...(this.connection && configIndex >= 0 ? [args[configIndex + 1]] : []), ...(sysFileIndex >= 0 ? [args[sysFileIndex + 1]] : [])];
      for (const path of paths) if (path) {
        try { rmSync(path, { recursive: true, force: true }); }
        catch (err) { agentLogger.warn({ err, path }, 'CLI temporary configuration cleanup failed'); }
      }
    };
    const binary = configuredCliBinary(built.binary);
    // Vendor CLIs that reuse the `claude` binary (z.ai GLM / Moonshot Kimi) inject
    // ANTHROPIC_BASE_URL + auth token via buildEnv — merge it over the adapter's env.
    const toolEnv = { ...buildCaches?.env, ...built.env, ...providerEnv };


    const previousCounters = this.parser?.getSideEffectCounters();
    if (previousCounters) this.pastParserCounters = mergeCounters(this.pastParserCounters ?? emptyCounters(), previousCounters);
    const invocationStartIteration = this.iteration;
    let invocationUsage: import('@/models/litellm-client').CompletionResult['usage'] = { inputTokens: 0, outputTokens: 0, totalTokens: 0, available: false };
    let capturedVendorId: string | undefined;
    let vendorAllowance: { usedPercent: number; resetsAt?: Date } | undefined;
    let vendorSessionStarted = false;
    let vendorReplied = false;
    // This run's writes of its vendor session record, in order. The close
    // handler waits for them before its own write or drop, so an early write
    // can never land after — and undo — the record the run ends with.
    let sessionWrites: Promise<void> = Promise.resolve();
    const recordSession = (id: string, acknowledged: { id: string; createdAt: string } | undefined) => {
      if (!ownsStoreKey()) return;
      sessionWrites = sessionWrites.then(() => saveCliSession(this.context.sessionId, storeKey!, {
        id, fingerprint: fingerprint!, lastUsedAt: new Date().toISOString(),
        generation: this.generation, ownerAgentId: this.context.id, ...(acknowledged ? { acknowledged } : {}),
        modelName: this.accountingModelName, credentialOwner: credentialOwnerId,
      })).catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'Failed to store CLI session id'));
    };
    let contextWrites = Promise.resolve();
    const observeContext = (observation: { model?: string; effort?: string; usedTokens?: number; contextWindow?: number; at?: string; source: string }) => {
      const previous = this.context.metadata.cliContext as Record<string, unknown> | undefined;
      if (previous && Object.entries(observation).every(([key, value]) => previous[key] === value)) return;
      const cliContext = { ...previous, ...observation, at: observation.at ?? (observation.usedTokens !== undefined ? new Date().toISOString() : previous?.at ?? new Date().toISOString()) };
      this.context.metadata.cliContext = cliContext;
      if (isRootAgent(this.context) && observation.usedTokens !== undefined) recordContextFill(this.context.sessionId, {
        promptTokens: observation.usedTokens,
        contextWindow: typeof cliContext.contextWindow === 'number' ? cliContext.contextWindow : undefined,
      });
      if (observation.model) cliRun.model = observation.model;
      if (observation.effort) cliRun.effort = observation.effort;
      this.context.metadata.cliRun = cliRun;
      contextWrites = contextWrites.then(() => agentRepository.mergeMetadata(this.context.id, { cliContext, cliRun: { ...cliRun } }))
        .catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'CLI context observation could not be saved'));
    };
    let contextReader: ReturnType<typeof codexContextReader> | undefined;
    let readingContext = false;
    const refreshCliContext = async () => {
      if (!contextReader || readingContext) return;
      readingContext = true;
      try { const reading = await contextReader(); if (reading) observeContext(reading); }
      finally { readingContext = false; }
    };
    let contextTimer: ReturnType<typeof setInterval> | undefined;
    const parser = this.parser = new CLIOutputParser(
      this.context.id,
      this.context.model,
      (type, data) => {
        const stats = (data as { stats?: { inputTokens?: number; outputTokens?: number; totalTokens?: number; cacheRead?: number; cacheCreation?: number; usageAvailable?: boolean } }).stats;
        if (type === 'thought' && stats?.totalTokens != null) {
          const messagesUsage = toolConfig.modelProvider === 'anthropic' || toolConfig.modelProvider === 'zai' || toolConfig.modelProvider === 'moonshot' || toolConfig.modelProvider === 'grok';
          const aggregateStats = messagesUsage || adapterKey === 'Antigravity';
          const input = (stats.inputTokens ?? 0) + (messagesUsage ? (stats.cacheRead ?? 0) + (stats.cacheCreation ?? 0) : 0);
          invocationUsage = { inputTokens: (aggregateStats ? 0 : invocationUsage.inputTokens) + input,
            outputTokens: (aggregateStats ? 0 : invocationUsage.outputTokens) + (stats.outputTokens ?? 0),
            totalTokens: (aggregateStats ? 0 : invocationUsage.totalTokens) + stats.totalTokens,
            cacheReadTokens: (aggregateStats ? 0 : invocationUsage.cacheReadTokens ?? 0) + (stats.cacheRead ?? 0),
            cacheCreationTokens: stats.cacheCreation, available: stats.usageAvailable ?? stats.totalTokens > 0 };
        }
        // Native tool uses feed the flow label (security/flow-guard.ts); bridged
        // Octipus tools are observed by ToolExecutor instead.
        const use = data as { type?: string; toolName?: string; args?: Record<string, unknown> } | null;
        if (type === 'action' && use?.type === 'cli_tool_use' && use.toolName && !CLI_BRIDGED_TOOL_RE.test(use.toolName)) {
          observeFlow(this.context.sessionId, { toolId: `cli-native:${use.toolName}`, action: use.toolName, args: use.args });
        }
        this.emit(type, data);
      },
      {
        onContext: observeContext,
        onCommentary: text => {
          if (!isRootAgent(this.context) || this.aborted) return;
          const generation = this.generation;
          this.commentaryDelivery = this.commentaryDelivery.then(async () => {
            const { getAgentService } = await import('./agent/service');
            await getAgentService().sendStatusUpdate(text, this.context, 'commentary', undefined, generation);
          }).catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'CLI commentary delivery failed'));
        },
        isBridgedTool: name => CLI_BRIDGED_TOOL_RE.test(name),
        onTurn: () => {
          // Iteration = model turns (C15). Tool-call count is tracked
          // separately by the UI (toolCalls.length); the server owns turns.
          this.iteration++;
          if (this.iteration > this.config.maxIterations) { this.abortReason = 'CLI agent exceeded its turn limit'; this.stop(); }
          this.emit('thought', { type: 'iteration_update', iteration: this.iteration });
        },
        onTurnCount: (turns) => {
          // Authoritative final count (Claude num_turns) — never regress.
          const totalTurns = invocationStartIteration + turns;
          if (totalTurns > this.iteration) {
            this.iteration = totalTurns;
            if (this.iteration > this.config.maxIterations) { this.abortReason = 'CLI agent exceeded its turn limit'; this.stop(); }
            this.emit('thought', { type: 'iteration_update', iteration: this.iteration });
          }
        },
        onTokenUsage: (tokens) => {
          // AGY reports step usage before its final aggregate. Retain those
          // observations if the process is cancelled or dies before result.
          if (adapterKey === 'Antigravity') invocationUsage = {
            inputTokens: invocationUsage.inputTokens + tokens.input,
            outputTokens: invocationUsage.outputTokens + tokens.output,
            totalTokens: invocationUsage.totalTokens + tokens.total,
            cacheReadTokens: (invocationUsage.cacheReadTokens ?? 0) + (tokens.cacheRead ?? 0), available: true,
          };
          this.totalTokens += tokens.total;
          // Spend proxy: fresh input + paid cache writes + output; cache reads excluded
          // (Plan 1's split, `billableTokens`) — a resumed session replaying
          // its whole context as cache reads must not look expensive, and a
          // well-cached session must not SIGKILL against a budget its fresh
          // tokens are nowhere near.
          this.billableTokensUsed += billableTokens({
            inputTokens: tokens.input, outputTokens: tokens.output, totalTokens: tokens.total,
            cacheReadTokens: tokens.cacheRead ?? 0, cacheCreationTokens: tokens.cacheCreation ?? 0,
            available: true,
          });
          const cap = this.config.maxTokenBudget;
          if (!this.budgetExceeded && cap > 0 && this.billableTokensUsed >= cap) {
            this.budgetExceeded = true;
            agentLogger.warn(
              { agentId: this.context.id, used: this.billableTokensUsed, cap },
              'CLI sub-agent exceeded token budget — killing subprocess',
            );
            this.stop();
          }
        },
        onSessionInit: () => { vendorSessionStarted = true; },
        onAllowance: (allowance) => { vendorAllowance = allowance; },
        onRunError: (reason) => {
          // Record the first CLI-reported failure; the close handler rejects
          // with it so the run surfaces as failed, not (no response) success.
          if (!this.runError) this.runError = reason;
        },
        // Codex assigns its own thread id (thread.started), once per run.
        // Write it as soon as the vendor announces it: a timeout, a kill or a
        // crash after this point would otherwise orphan the thread — it exists
        // on disk, we just forgot its id. The vendor has not answered yet, so
        // the cursor stays what the conversation held before this run: a
        // resume off this row re-sends this turn rather than skipping it.
        onVendorSession: (id) => {
          if (adapterKey === 'Codex CLI') { contextReader = codexContextReader(id, env); void refreshCliContext().catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'Initial CLI context reading unavailable')); }
          capturedVendorId = id;
          recordSession(id, previouslyAcknowledged);
        },
        // The vendor is answering, so its conversation now holds this turn:
        // the run's one early write, with this turn's cursor. A Claude first
        // run has no other early write — its id is minted, not announced — so
        // until this a stopped or failed first turn left no record and the
        // next turn started cold. A stopped resumed turn now also stops
        // re-sending a message its vendor already holds; one stopped before
        // the vendor answered keeps the old cursor, and the message is re-sent.
        onVendorReply: () => {
          if (vendorReplied) return;
          vendorReplied = true;
          const id = capturedVendorId || resume?.id;
          if (id) recordSession(id, this.userCursor ?? previouslyAcknowledged);
        },
      },
      workspaceCwd,
    );

    agentLogger.info(
      { tool: toolConfig.name, hasSystemPrompt: !!systemPrompt, cwd: workspaceCwd },
      'CLI agent context',
    );

    // Retention is capped (C13, `writePromptDump`). Never for a session whose
    // text stays in its own rows (federation F-D11), as in `AgentWorker`.
    if (getConfig().agent?.promptDumps !== false && !contentStorageOffFor(this.context)) {
      const ts = new Date().toISOString().replace(/[:.]/g, '-');
      const body = [
        `# Agent ${this.context.id}`,
        `tool: ${toolConfig.name}`,
        `model: ${this.context.model}`,
        `cwd: ${workspaceCwd}`,
        '',
        '## System Prompt',
        systemPrompt || '(none)',
        '',
        '## User Prompt',
        prompt || '(none)',
        '',
        '## stdinPrompt',
        images.length ? '[multimodal input: original image bytes omitted from prompt dump]' : stdinPrompt || '(none)',
        '',
        '## CLI args',
        '```',
        // The prompt and system prompt are printed in full above; don't re-inline
        // them here (they're the "-p <prompt>" / "--append-system-prompt <sys>"
        // args and make the dump look duplicated). Redact any oversized arg —
        // only prompt/system-prompt bodies are ever this long.
        [binary, ...args.map((a) => (a.length > 400 ? `<${a.length} chars — see sections above>` : a))].join(' '),
        '```',
      ].join('\n');
      writePromptDump(`${ts}_${this.context.id}_${toolConfig.name.replace(/\s+/g, '-')}.md`, body, { agentId: this.context.id, cli: toolConfig.name });
    }

    // Cleanup helper — removes temp context files and any ephemeral per-spawn
    // VIBE_HOME the arg builder created for vibe's MCP registration.
    const tempVibeHome = toolEnv?.VIBE_HOME;
    // In a space the CLI's tools run in the run's own tool home (§9.5),
    // removed with the context files.
    let toolHome: SpaceToolHome | null = null;
    let scratch: ManagedTemporaryDirectory | null = null;
    const cleanupContextFiles = () => {
      scratch?.dispose();
      clearInterval(contextTimer);
      if (tempVibeHome && tempVibeHome.includes('octipus-cli')) {
        try { rmSync(tempVibeHome, { recursive: true, force: true }); } catch { /* already gone */ }
      }
      toolHome?.dispose();
    };
    if (this.context.space) {
      try {
        toolHome = await openSpaceToolHome({ ...this.context, space: this.context.space });
      } catch (err) {
        cleanupContextFiles();
        throw err;
      }
    }

    // On Windows: shell: true is required for .cmd wrappers, and prompts are piped
    // via stdin (set up by CLIArgumentBuilder) to avoid shell argument mangling.
    //
    // useShell:false override — when the adapter has already wrapped the call in a
    // shell of its own (e.g. Gemini-on-Windows uses powershell.exe with a generated
    // .ps1 to dodge cmd.exe argv re-tokenization), we MUST NOT double-wrap or
    // Node's shell:true escaping mangles the prompt all over again.
    const useShellForSpawn = useShell !== false && process.platform === 'win32';
    const baseEnv = cliEnvFor(this.credentialOwner, toolConfig, { ...toolEnv,
        ...(this.connection ? { OCTIPUS_AGENT_URL: this.connection.url, OCTIPUS_AGENT_KEY: this.connection.key } : {}),
      }, settings.inheritApiKeys === true);
    // Bridge-only vendors need their own login, not the workstation's native
    // tool configuration. Project tools receive that identity through Octipus.
    const initialEnv = toolHome ? cliSpaceEnv(baseEnv, toolHome)
      : toolConfig.octipusToolsOnly ? baseEnv : nativeCliEnvironment(this.context, baseEnv);
    // muse's config directory stays the run's own (`prepareMuseHome`).
    if (muse) initialEnv.XDG_CONFIG_HOME = muse.home;
    const runtimeCredentials = await environmentCredentialOptions(this.context, { env: initialEnv }).catch((error: unknown) => { cleanupContextFiles(); throw error; });
    // Workstation identity and credential shaping must not replace an adapter's
    // isolated configuration home. Project tools still use the chosen environment
    // through the bridge; the vendor process reads only its managed configuration.
    const env = toolConfig.octipusToolsOnly
      ? { ...runtimeCredentials.options.env, ...built.env }
      : runtimeCredentials.options.env;
    try {
      scratch = createManagedTemporaryDirectory();
      Object.assign(env, scratch.env, laneEnv(this.context.metadata as Record<string, unknown> | undefined));
      const launchCleanup = this.launchCleanup;
      this.launchCleanup = () => { scratch?.dispose(); launchCleanup?.(); };
    } catch (error) { cleanupContextFiles(); throw error; }
    if (adapterKey === 'Codex CLI') {
      const defaults = await codexRuntimeInfo(env, workspaceCwd);
      observeContext({ ...(configuredModel || defaults.model ? { model: configuredModel ?? defaults.model } : {}),
        ...(cliRun.effort || defaults.effort ? { effort: cliRun.effort ?? defaults.effort } : {}),
        ...(defaults.contextWindow ? { contextWindow: defaults.contextWindow } : {}), source: 'CLI configuration' });
      if (resume?.id) contextReader = codexContextReader(resume.id, env);
    }
    return new Promise<string>((resolve, reject) => {
      if (this.aborted) { cleanupContextFiles(); reject(new Error('Agent was aborted before CLI spawn')); return; }
      try { assertWindowsCmdLineFits(binary, args, process.platform, useShellForSpawn); } catch (err) { cleanupContextFiles(); reject(err); return; }
      this.processExited = false;
      // `shell: true` hands the command line to cmd.exe, and Node joins
      // `[command, ...args]` with plain spaces, quoting nothing. An unquoted
      // `C:\Program Files\…` therefore arrives as the command `C:\Program` plus
      // two stray arguments — which is how every CLI installed under Program
      // Files (and `process.execPath` itself) failed with "Der Befehl ... ist
      // entweder falsch geschrieben".
      //
      // Arguments split the same way, and they are likelier to carry a space
      // than the binary is: `--add-dir C:\Users\John Doe\repo` is an ordinary
      // workspace. cmd.exe's `/s` strips only the outer pair Node adds, so the
      // inner quotes survive on both. Shared with `execCli` (cli-provider.ts)
      // — same shell:true quoting rule, one place: escapes embedded quotes
      // and doubles a trailing backslash run before the closing quote rather
      // than leaving a quote-bearing or backslash-terminated value unquoted.
      const shellQuote = (value: string): string => (useShellForSpawn ? windowsShellQuote(value) : value);
      const quoteArg = windowsShellQuoter(binary);
      // nosemgrep: javascript.lang.security.detect-child-process.detect-child-process -- binary from the configured CLI tool, args built by its adapter; shell only on Windows with every value quoted (windowsShellQuote); the flagged `opts` carries two booleans that pick resume mode and cold-history length
      const proc = spawn(shellQuote(binary), useShellForSpawn ? args.map(quoteArg) : args, {
        env,
        cwd: built.cwd ?? workspaceCwd,
        stdio: ['pipe', 'pipe', 'pipe'],
        // No spawn-option `timeout` — the single timeout source is the
        // hardTimeout below, which stamps abortReason='timeout' so a timeout
        // always surfaces as a timeout, not "exited with code null" (C8).
        shell: useShellForSpawn,
        windowsHide: true,
        // A private group lets temporary cleanup wait for native descendants.
        detached: process.platform !== 'win32',
      });
      scratch.attach(proc.pid, process.platform !== 'win32');
      proc.once('spawn', () => {
        if (this.executionDiagnostics) this.executionDiagnostics.providerStartedAt = new Date().toISOString();
        if (toolConfig.bufferOutput && !this.aborted) {
          this.emit('thought', {
            status: 'running',
            message: `${toolConfig.name} is running. Live progress and iteration counts are unavailable; output arrives when it finishes.`,
          });
        }
      });
      // 'exit' fires when the process terminates (before streams flush).
      proc.once('exit', () => {
        this.processExited = true;
        // Stopped (cancel, timeout, kill): the vendor session is safe to hand
        // to a retry now, without waiting for the run promise to settle.
        if (this.aborted) releaseCliSessions(this.context.id);
      });

      // EPIPE guard (low): a child that exits before reading stdin makes the
      // write throw asynchronously — attach the handler BEFORE writing.
      if (proc.stdin) {
        proc.stdin.on('error', (err: NodeJS.ErrnoException) => {
          if (err.code !== 'EPIPE') {
            agentLogger.debug({ err, agentId: this.context.id }, 'CLI stdin error');
          }
        });
        if (stdinPrompt) proc.stdin.write(stdinPrompt);
        // muse serve: input stays open until the turn ends (`museProtocolStep`).
        if (!built.keepStdinOpen && !built.museTurn) proc.stdin.end();
      }

      this.process = proc;
      if (adapterKey === 'Codex CLI') {
        contextTimer = setInterval(() => { void refreshCliContext().catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'CLI context refresh failed')); }, 5000);
        contextTimer.unref();
      }
      this.acceptsLiveGuidance = built.keepStdinOpen === true;
      this.liveTools.clear();
      this.seenLiveTools.clear();
      this.liveTurnActive = true;
      this.liveResultsPending = 1;
      this.wakeForGuidance();

      // Single hard timeout: force-kill on overrun and stamp abortReason so
      // run() reports "timed out" instead of "aborted by user". timeout <= 0
      // means unlimited (matches AgentWorker.withTimeout).
      const hardTimeout = this.config.timeout > 0 ? setInterval(() => {
        if (!this.aborted && !this.processExited && this.elapsed() >= this.config.timeout) {
          this.abortReason = `CLI agent ${toolConfig.name} timed out after ${this.config.timeout}ms of active work`;
          this.stop();
        }
      }, 250) : undefined;

      let accumulatedText = '';
      // stderr ring buffer — keep only the tail so a chatty CLI can't pin
      // memory, and we still have the last N chars to surface on failure (C4).
      let stderr = '';
      const STDERR_TAIL = 8192;
      let lineBuffer = '';
      let consecutiveNonJson = 0;
      let nonJsonWarned = false;
      // Buffer-at-end tools (e.g. vibe --output json) emit their whole result as
      // one blob at process close, not incremental stream-json events. For those
      // we collect raw stdout and run parseOutput on the full buffer in `close`.
      let rawStdout = '';
      // Muse Code's isolation is fixed before launch by its per-run config
      // (`prepareMuseHome`'s `run.toolset`), which muse enforces; it reports
      // none in-stream, so there is nothing to wait for.
      let isolationVerified = !toolConfig.octipusToolsOnly || adapterKey === 'Muse Code';
      let agyResultReceived = false;
      // Both newline-delimited events and the final EOF record pass here.
      const verifyIsolation = (event: Record<string, unknown>): boolean => {
        if (!toolConfig.octipusToolsOnly) return true;
        // Startup failures can precede init; retain diagnostics, never accept success without init.
        if (!isolationVerified && adapterKey === 'Antigravity' && event.event === 'result' && event.result && typeof event.result === 'object' && 'status' in event.result && event.result.status !== 'SUCCESS') {
          parser.parse(event, adapterKey);
          this.stop();
          return false;
        }
        const init = adapterKey === 'Antigravity' ? event.event === 'init' : event.type === 'system' && event.subtype === 'init';
        const reason = !init && !isolationVerified ? `${toolConfig.name} did not provide verified scoped tool isolation before output.`
          : adapterKey === 'Antigravity' ? agyIsolationError(event, built.cwd ?? workspaceCwd, resume && !resume.isFirstRun ? resume.id : undefined)
            : init ? grokToolIsolationError(event) : undefined;
        if (reason) {
          this.runError = reason;
          this.stop();
          return false;
        }
        if (adapterKey === 'Antigravity') {
          if (agyResultReceived) {
            this.runError = 'Antigravity emitted activity after its terminal result.';
            this.stop();
            return false;
          }
          if (event.event === 'result') agyResultReceived = true;
        }
        if (init) isolationVerified = true;
        return true;
      };

      proc.stdout.on('data', (chunk: Buffer) => {
        if (this.aborted) return; // Stop processing events after abort
        if (toolConfig.bufferOutput) {
          rawStdout += chunk.toString();
          return;
        }
        lineBuffer += chunk.toString();
        const lines = lineBuffer.split('\n');
        lineBuffer = lines.pop() || '';

        for (const line of lines) {
          if (!line.trim() || this.aborted) continue;
          try {
            const event = runtimeCredentials.mask(JSON.parse(line));
            if (!verifyIsolation(event)) continue;
            if (built.museTurn) {
              const step = museProtocolStep(event, built.museTurn);
              if (step.write && proc.stdin?.writable) proc.stdin.write(step.write);
              if (step.end) proc.stdin?.end();
            }
            if (built.keepStdinOpen && event.type === 'control_response' && this.steeringInterrupt && event.response?.request_id === this.steeringInterrupt.requestId) {
              if (event.response.subtype !== 'success') {
                const failed = this.failUnacknowledgedCancellation('interrupt was rejected');
                clearTimeout(this.steeringInterruptTimer);
                this.steeringInterruptTimer = undefined;
                this.steeringInterrupt = undefined;
                if (!failed) this.submitLiveGuidance();
              } else {
                this.steeringInterrupt.acknowledged = true;
                this.finishSteeringInterrupt();
              }
              continue;
            }
            if (built.keepStdinOpen && event.type === 'assistant') {
              // Register the entire parallel batch before parser callbacks can
              // steer, so completing one tool cannot interrupt its sibling.
              for (const block of event.message?.content ?? []) {
                if (block.type === 'tool_use' && block.id && !this.seenLiveTools.has(block.id)) {
                  this.seenLiveTools.add(block.id);
                  this.liveTools.add(block.id);
                }
              }
            }
            if (built.keepStdinOpen && event.type === 'control_request') {
              void answerCliPermissionRequest(event, this.context, (type, data) => this.emit(type, data), this.abortController.signal,
                this.bridge ? () => this.availableBridgeTools() : undefined,
                workspaceCwd,
              ).then(response => {
                if (!this.aborted && proc.stdin?.writable) proc.stdin.write(JSON.stringify(response) + '\n');
              }).catch((err: unknown) => {
                if (this.aborted || this.abortController.signal.aborted) return;
                this.runError = `CLI permission protocol failed: ${err instanceof Error ? err.message : String(err)}`;
                this.stop();
              });
              continue;
            }
            if (built.keepStdinOpen && event.type === 'user' && typeof event.uuid === 'string') {
              const guidance = this.liveGuidance.get(event.uuid);
              if (guidance) {
                this.liveGuidance.delete(event.uuid);
                this.liveGuidancePassed.delete(event.uuid);
                this.messages.push(...guidance);
                this.emit('thought', { type: 'steering_delivered', delivery: 'CLI acknowledged input', id: event.uuid });
                queueMicrotask(() => this.wakeForGuidance());
              }
            }
            // A result can belong to the previous turn while submitted input
            // is still queued. Keep stdin available for that turn's permission
            // responses until the vendor acknowledges the guidance.
            const turnDiagnostics = [event.result, ...(Array.isArray(event.errors) ? event.errors : [])]
              .filter((value): value is string => typeof value === 'string' && !!value.trim());
            const noDiagnostics = (event.result == null || event.result === '')
              && (event.errors == null || (Array.isArray(event.errors) && event.errors.length === 0));
            const expectedCancellation = turnDiagnostics.length > 0
              && (event.result == null || typeof event.result === 'string')
              && (event.errors == null || (Array.isArray(event.errors) && event.errors.every((value: unknown) => typeof value === 'string')))
              && turnDiagnostics.every(value => /^(?:error:\s*)?(?:\[request interrupted by user\]|(?:(?:execution|request|turn|operation|run|task)\s+(?:was\s+)?)?(?:interrupted|aborted)(?: by user)?)[.!]?$/i.test(value.trim())
                // Claude 2.1.312 also reports this structural diagnostic when
                // our interrupt ends a turn immediately after a tool result.
                || value.trim() === '[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=tool_use');
            const interruptedCancellation = built.keepStdinOpen && event.type === 'result' && !!this.steeringInterrupt
              && event.subtype === 'error_during_execution' && (noDiagnostics || expectedCancellation);
            if (interruptedCancellation) this.steeringInterrupt!.cancellationReported = true;
            consecutiveNonJson = 0;
            // Claude can end an interrupted turn with no diagnostic at all.
            // Account for it while waiting for the matching control response;
            // rejection, timeout or exit without acknowledgement still fails.
            // A coincident EACCES/provider failure remains a failure.
            const result = parser.parse(interruptedCancellation ? { ...event, subtype: 'success', is_error: false } : event, adapterKey);
            if (built.keepStdinOpen && event.type === 'result') {
              this.liveResultsPending = Math.max(0, this.liveResultsPending - 1);
              this.liveTurnActive = this.liveResultsPending > 0;
              this.liveTools.clear();
              if (this.runError) {
                clearTimeout(this.steeringInterruptTimer);
                this.steeringInterruptTimer = undefined;
                this.steeringInterrupt = undefined;
                this.acceptsLiveGuidance = false;
                proc.stdin?.end();
              } else if (this.steeringInterrupt) this.finishSteeringInterrupt();
              else if (this.steeringQueue.length && !this.liveTurnActive) this.submitLiveGuidance();
              else if (this.liveGuidance.size === 0 && !this.liveTurnActive) {
                this.acceptsLiveGuidance = false;
                proc.stdin?.end();
              }
              queueMicrotask(() => this.wakeForGuidance());
            }
            if (built.keepStdinOpen && event.type === 'user' && Array.isArray(event.message?.content)) {
              for (const block of event.message.content) {
                if (block.type === 'tool_result') this.liveTools.delete(block.tool_use_id);
              }
              queueMicrotask(() => this.wakeForGuidance());
            }
            if (result) {
              if (result.replace) {
                accumulatedText = result.text;
              } else {
                accumulatedText += result.text;
              }
              this.partialOutput = accumulatedText.slice(-20_000);
            }
          } catch {
            agentLogger.debug({ line: runtimeCredentials.mask(line).slice(0, 200) }, 'Non-JSON CLI output');
            // JSONL discipline (low): a version banner or non-JSON preamble
            // used to silently degrade to "(no response)". After N consecutive
            // non-JSON lines, surface one visible warning event.
            if (++consecutiveNonJson >= 5 && !nonJsonWarned) {
              nonJsonWarned = true;
              this.emit('observation', {
                type: 'warning',
                message: `CLI ${toolConfig.name} is emitting non-JSON output; results may be incomplete`,
                sample: runtimeCredentials.mask(line).slice(0, 200),
              });
            }
          }
        }
      });

      proc.stderr.on('data', (chunk: Buffer) => {
        stderr += chunk.toString();
        if (stderr.length > STDERR_TAIL) stderr = stderr.slice(-STDERR_TAIL);
      });

      proc.on('close', async (code, signal) => {
        clearInterval(contextTimer);
        stderr = runtimeCredentials.mask(stderr);
        rawStdout = runtimeCredentials.mask(rawStdout);
        if (this.executionDiagnostics) Object.assign(this.executionDiagnostics, { exitCode: code, signal });
        this.acceptsLiveGuidance = false;
        this.failUnacknowledgedCancellation('CLI exited before acknowledging the interrupt');
        clearTimeout(this.steeringInterruptTimer);
        this.steeringInterruptTimer = undefined;
        this.steeringInterrupt = undefined;
        this.liveTools.clear();
        this.seenLiveTools.clear();
        this.liveTurnActive = false;
        this.liveResultsPending = 0;
        // A pipe write is not an acknowledgement. Retain unacknowledged input
        // for the bridge/follow-up path if the vendor exited without reading it.
        this.steeringQueue.unshift(...[...this.liveGuidance.values()].flat());
        this.liveGuidance.clear();
        this.liveGuidancePassed.clear();
        clearInterval(hardTimeout);
        this.process = null;
        // C5: any throw in this async handler used to leave the executeCLI
        // promise unsettled forever (agent stuck "running"). Wrap the whole
        // body so a DB/parse error rejects instead of hanging.
        try {
          await refreshCliContext().catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'Final CLI context reading unavailable'));
          await contextWrites;
          cleanupContextFiles();

          // Buffer-at-end tools: parse the whole accumulated stdout via the
          // tool's parseOutput, then post-parse tool_calls into events so the
          // UI shows what happened (no silent zero-event vibe/agy runs).
          if (toolConfig.bufferOutput) {
            try {
              const parsed = toolConfig.parseOutput(rawStdout, startTime);
              accumulatedText = parsed.content;
              invocationUsage = parsed.usage;
              if (parsed.usage.totalTokens > 0) {
                this.totalTokens += parsed.usage.totalTokens;
                // No cache breakdown from buffer-at-end tools — billable = total.
                this.billableTokensUsed += billableTokens(parsed.usage);
              }
            } catch (err) {
              agentLogger.warn({ err, agentId: this.context.id, tool: toolConfig.name }, 'Buffer-mode parseOutput failed; falling back to raw stdout');
              accumulatedText = rawStdout.trim();
            }
            try { parser.postParseBufferedEvents(toolConfig.name, rawStdout); } catch (err) {
              agentLogger.debug({ err, agentId: this.context.id }, 'Buffered event post-parse failed');
            }
          } else if (lineBuffer.trim()) {
            // Process remaining streamed line buffer
            try {
              const event = runtimeCredentials.mask(JSON.parse(lineBuffer));
              const result = verifyIsolation(event) ? parser.parse(event, adapterKey) : null;
              if (result) {
                if (result.replace) accumulatedText = result.text;
                else accumulatedText += result.text;
              }
            } catch {
              if (!accumulatedText && lineBuffer.trim()) {
                accumulatedText = runtimeCredentials.mask(lineBuffer.trim());
              }
            }
          }

          if (!isolationVerified && !this.runError) {
            this.runError = `${toolConfig.name} did not provide verified scoped tool isolation before completion.`;
          }

          if (adapterKey === 'Antigravity' && !agyResultReceived && !this.runError && !this.aborted && code === 0 && !signal) {
            this.runError = 'Antigravity exited without a terminal result; completion is unverified.';
          }

          // Background work the CLI started and never reported finished died
          // with the process. Nothing can keep it alive; say so loudly.
          const lostBackground = parser.getOpenBackgroundTasks();
          if (lostBackground.length) {
            const note = `CLI exited with ${lostBackground.length} background task(s) still running: ${lostBackground.join('; ')} — their work was lost`;
            agentLogger.warn({ agentId: this.context.id, lostBackground }, 'CLI exited with open background tasks');
            this.emit('observation', { type: 'warning', message: note });
            accumulatedText = `${accumulatedText}${accumulatedText ? '\n\n' : ''}⚠ ${note}`;
          }

          if (!invocationUsage.available) {
            // Adapters or failed invocations without usage reports need an estimate
            // from characters so token budgets and pipeline pools stop treating
            // these runs as free; the row is marked as an estimate.
            const est = (s: string | null | undefined) => Math.ceil((s?.length ?? 0) / 4);
            // Encoded pixels are not text tokens. Match the native worker's
            // fixed image estimate when the CLI supplies no real usage.
            const stdinChars = Math.max(0, (stdinPrompt?.length ?? 0) -
              (adapterKey === 'Claude Code' ? images.reduce((sum, image) => sum + image.data.length, 0) : 0));
            const inputTokens = est(systemPrompt) + est(prompt) + Math.ceil(stdinChars / 4) + images.length * 1500;
            const outputTokens = est(accumulatedText);
            invocationUsage = { inputTokens, outputTokens, totalTokens: inputTokens + outputTokens, available: true, estimated: true };
            this.totalTokens += invocationUsage.totalTokens;
            this.billableTokensUsed += billableTokens(invocationUsage);
          }
          await recordProviderUsage({ model: this.context.model, modelConfigName: this.accountingModelName, messages: [], ...usageContextOf(this.context), requestType: 'cli' }, 'cli', { model: this.context.model, usage: invocationUsage }, code !== 0 || this.aborted || !!this.runError);
          // The vendor said its subscription allowance is spent (muse): the next
          // run would fail, so the quota is marked now, until the reported reset.
          const allowanceSpent = !!vendorAllowance && vendorAllowance.usedPercent >= 100;
          if (allowanceSpent) await quotaTracker.markExhausted(quotaKey, vendorAllowance!.resetsAt);
          // Every write below follows the run's early writes, never races them.
          await sessionWrites;

          // A keyed child stopped by a turn limit (ours, or Claude's
          // error_max_turns), a timeout or a cancel still records its vendor
          // session (without a cursor) so its next run on the task resumes —
          // only if the vendor confirmed the session this run, and unless a
          // retry already holds the key. Over budget, it is dropped instead:
          // the next run starts cold rather than inherit the spent context.
          if (!root && ownsStoreKey()) {
            const confirmedId = capturedVendorId || (vendorSessionStarted ? resume?.id : undefined);
            const hitTurnLimit = /max-turns limit/.test(this.runError ?? '');
            if (this.budgetExceeded) {
              await dropCliSession(this.context.sessionId, storeKey!)
                .catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'Failed to drop over-budget CLI session id'));
            } else if ((this.aborted || hitTurnLimit) && confirmedId) {
              await saveCliSession(this.context.sessionId, storeKey!, {
                id: confirmedId, fingerprint: fingerprint!, lastUsedAt: new Date().toISOString(),
                generation: this.generation, ownerAgentId: this.context.id,
                modelName: this.accountingModelName, credentialOwner: credentialOwnerId,
              }).catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'Failed to store stopped CLI session id'));
            }
          }

          if (this.budgetExceeded) {
            reject(new BudgetExceededError({
              agentId: this.context.id,
              // The gate that set `budgetExceeded` compared the billable
              // figure; reporting the grand total made the error say a number
              // that was never checked against the cap.
              used: this.billableTokensUsed,
              cap: this.config.maxTokenBudget,
            }));
            return;
          }

          if (this.aborted) {
            // Abort surfaces via run() (which throws abortReason → stopped);
            // resolve here with whatever was captured so the caller sees it.
            resolve(accumulatedText || 'Task was stopped. Would you like to adjust the request or start something new?');
            return;
          }

          // Only a FAILED run can be a quota failure. Matching a clean run's
          // answer text rejected any answer that merely mentioned "quota" or
          // "exceeded", and marked the provider exhausted for an hour.
          // Match only the vendor's error channels (stderr, the reported run
          // error), never the agent's own answer text: a run failing on e.g.
          // max-turns whose answer quoted a quota error re-armed the block.
          if (stderr || this.runError) {
            const safe = await redactAgentDiagnostics(this.context.userId, this.context.workspaceId ?? null,
              { stderr, runError: this.runError }).catch(() => { throw new Error('CLI failure diagnostics withheld: credential redaction is unavailable'); }) as { stderr: string; runError: string | null };
            stderr = safe.stderr;
            this.runError = safe.runError;
          }
          const failed = code !== 0 || !!signal || !!this.runError;
          if (failed && (allowanceSpent || toolConfig.isQuotaError(`${stderr}\n${this.runError ?? ''}`))) {
            const quotaMessage = `${stderr}\n${this.runError ?? ''}`;
            const resetsAt = (allowanceSpent ? vendorAllowance!.resetsAt : undefined) ?? providerResetAt(quotaMessage);
            if (!allowanceSpent) await quotaTracker.markExhausted(quotaKey, resetsAt);
            reject(Object.assign(new ClassifiedError({ reason: FailoverReason.QUOTA_EXHAUSTED, recovery: RecoveryAction.FALLBACK_PROVIDER,
              providerHint: toolConfig.quotaProvider, message: `Quota exhausted for ${toolConfig.name}: ${quotaMessage}`, metadata: { resetsAt: resetsAt?.toISOString() } }), { cliDiagnostics: { exitCode: code, signal, stderr, credentialSource: credentialOwnerId ? 'personal_cli' : 'operator_cli', credentialOwnerId: credentialOwnerId ?? null, quotaProvider: toolConfig.quotaProvider } }));
            return;
          }

          // A resumed vendor session can be gone (Claude: "No conversation
          // found with session ID: <id>"; Codex resume errors out rather than
          // silently starting a new thread) — drop the stale id and retry
          // once, cold, with the full prompt, so the turn is not lost.
          // `resume` is undefined on a forceCold retry (computed above), so
          // this can never recurse.
          //
          // This MUST come before the `runError` rejection below. Claude handed
          // a stale id emits a `result` with `is_error: true` AND exits
          // non-zero, so `runError` is set — rejecting on it first made the
          // recovery unreachable, the stale id was never dropped, and every
          // later turn failed identically. Permanent, not a one-off. The vendor
          // says so on both channels, so match both.
          // Muse: a resumed session keeps the workspace root it was started
          // with; once that is not the trusted placeholder any more (moved
          // workspace, other temp dir) muse loads no MCP server and refuses
          // the toolset — the session is as unusable as a missing one.
          const deadSessionEvidence = `${stderr}\n${this.runError ?? ''}`;
          if (!opts?.forceCold && resume && (this.runError || (code !== 0 && code !== null)) && /no conversation found|session not found|sessionNotFound|invalid run configuration: unknown tool names/i.test(deadSessionEvidence)) {
            await dropCliSession(this.context.sessionId, storeKey!);
            agentLogger.warn({ agentId: this.context.id, adapterKey, id: resume.id }, 'Vendor CLI session is gone — retrying cold with the full prompt');
            // The dead attempt's error must not outlive it: `runError` is a
            // worker field, and a leftover value makes the cold retry reject on
            // the failure it was spawned to recover from — and marks a
            // successful retry 'failed' in the terminal bookkeeping.
            this.runError = null;
            resolve(this.executeCLI({ forceCold: true }));
            return;
          }

          // The prompt did not fit the model: a cold transcript too long for
          // it, or a resumed conversation too full to take another turn. Retry
          // once, cold, on a quarter of the transcript budget. The stored
          // record is dropped: the vendor reports the overflow as its own
          // answer (`onVendorReply` already advanced the cursor), and the
          // thread it names is too full for another turn either way — kept,
          // a failed retry would leave the next turn resuming it again.
          if (!opts?.tightened && (this.runError || (code !== 0 && code !== null)) && PROMPT_TOO_LONG.test(deadSessionEvidence)) {
            if (ownsStoreKey()) await dropCliSession(this.context.sessionId, storeKey!)
              .catch(err => agentLogger.warn({ err, agentId: this.context.id }, 'Failed to drop overflowing CLI session id'));
            agentLogger.warn({ agentId: this.context.id, adapterKey, resumed: this.resuming }, 'CLI prompt did not fit the model context — retrying cold on a shorter transcript');
            this.runError = null;
            resolve(this.executeCLI({ forceCold: true, tightened: true }));
            return;
          }

          // CLI reported its own failure (Claude error_max_turns/is_error,
          // codex turn.failed/error) — never resolve as success (C3).
          if (this.runError) {
            reject(Object.assign(new Error(this.runError), { cliDiagnostics: { exitCode: code, signal, stderr, credentialSource: credentialOwnerId ? 'personal_cli' : 'operator_cli', credentialOwnerId: credentialOwnerId ?? null, quotaProvider: toolConfig.quotaProvider } }));
            return;
          }

          // Non-zero exit — fail with the code + stderr tail, even when there
          // was partial stdout. Resolving success on a crashed run hid real
          // failures (C4).
          if (code !== 0 || signal) {
            const diagnostic = stderr.split('\n')
              .filter(line => !isCodexHookTrustWarning(line))
              .join('\n').trim().slice(-1000);
            const reason = signal ? `signal ${signal}` : `code ${code ?? 'unknown'}`;
            const message = `CLI ${binary} exited with ${reason}: ${diagnostic || 'no failure diagnostic reported'}`;
            agentLogger.error({ agentId: this.context.id, exitCode: code, signal, stderrTail: stderr.slice(-4000) }, message);
            reject(Object.assign(new Error(message), { cliDiagnostics: { exitCode: code, signal, stderr, credentialSource: credentialOwnerId ? 'personal_cli' : 'operator_cli', credentialOwnerId: credentialOwnerId ?? null, quotaProvider: toolConfig.quotaProvider } }));
            return;
          }

          // The assistant reply is persisted once, by AgentService after the
          // output guard — this worker used to write a second, unguarded row.

          agentLogger.info(
            { agentId: this.context.id, tool: toolConfig.name, durationMs: Date.now() - startTime, iterations: this.iteration },
            'CLI sub-agent completed',
          );

          const vendorId = capturedVendorId || resume?.id;
          if (ownsStoreKey() && vendorId) await saveCliSession(this.context.sessionId, storeKey!, {
            id: vendorId, fingerprint: fingerprint!, lastUsedAt: new Date().toISOString(),
            generation: this.generation, ownerAgentId: this.context.id, acknowledged: this.userCursor ?? previouslyAcknowledged,
            modelName: this.accountingModelName, credentialOwner: credentialOwnerId,
          });
          resolve(runtimeCredentials.mask(accumulatedText) || '(no response)');
        } catch (err) {
          reject(err instanceof Error ? err : new Error(String(err)));
        }
      });

      proc.on('error', (err) => {
        clearInterval(hardTimeout);
        this.processExited = true;
        try { cleanupContextFiles(); } catch { /* best effort */ }
        this.process = null;
        reject(new Error(`Failed to spawn ${binary}: ${err.message}`));
      });
    });
  }
}

/** True if a process with `pid` is still alive (signal 0 probe). */
function isProcessAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    // ESRCH = no such process; EPERM = alive but not ours (still alive).
    return (err as NodeJS.ErrnoException).code === 'EPERM';
  }
}

export { buildChildEnv } from './cli-child-env';
