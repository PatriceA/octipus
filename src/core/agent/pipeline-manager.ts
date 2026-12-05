import { hasPipelineAutonomy, executionEnvironmentFor } from '@/security/execution-environments';
import type { PipelineReplayReceipt, PipelineReplayScope } from '@/shared/pipeline-replay';
import { withAgentOrigin } from '@/core/agent-origin';
import { workPlanRepository } from '@/db/repositories/work-plan-repository';
import { pipelineNewDenialSummary } from './pipeline-status';
import { stageHostServices, stageEnvironmentReason, stagePolicyRepairReason, StageEnvironmentError, coordinatorCriterion, coordinatorCriterionSatisfied } from './pipeline-environment';
import type { PendingStageApproval } from '@/shared/pipeline-approval';
import { replyAnswer } from './approval-manager';
import { WorkerInterruptedError } from '@/core/interruption';
import { pipelineBudget } from './pipeline-budget';
import { proposedPipelinePermissionProfileSchema, permissionProfileDisclosure } from '@/shared/pipeline-permissions';
import { classifyError, FailoverReason } from '@/core/errors/classification';
import { providerResetAt } from '@/core/errors/provider-recovery';
import { getAgentManager } from '@/core/agent-manager';
import { workPlanStateSchema } from '@/shared/work-plan';
import { getRoleConfig } from './roles';
import { UnknownRoleError } from './role-registry';
import { withExecutionSignal } from '@/core/execution-scope';
import { can, SpaceError } from '@/security/space-access';
import { buildAgentContext, resolveAgentScope, withAgentUsage } from './context';
import type { AgentTrigger } from '@/core/types';
import { actionRecovery } from '@/core/action-recovery';
import { channelCanPrompt } from '@/security/approval-policy';
import { getConfig } from '@/config';
import { AsyncLocalStorage } from 'node:async_hooks';
import { createHash, randomUUID } from 'node:crypto';
import { isConcurrencyLimitError } from '@/core/errors/concurrency-limit';
import { adoptWorktree, branchOf, commitWorktree, createWorktree, gitTopLevelOf, headOf, inheritedTreeMetadata, mergeBaseIntoWorktree, mergeWorktree, removeWorktree, rollbackProject } from '@/core/swarm/worktree';
import type { LaneState, LaneWorktree } from '@/shared/pipeline-lanes';
import { removedAnything, teardownLane } from './lane-teardown';
import { type BodyOutcome, heavyGateFor, type LaneItem, type LanesResult, releaseHeavyGate, runLanes, runRepoPath, Semaphore } from './pipeline-lanes';
import { and, desc, eq, gte, inArray, ne, sql } from 'drizzle-orm';
import { getNotificationService } from '@/core/notification-service';
import { recordRunEvent } from '@/core/run-log';
import type { SideEffectCounters } from '@/core/swarm/receipt';
import type { AgentContext } from '@/core/types';
import { getDb } from '@/db/postgres';
import { messageRepository } from '@/db/repositories/message-repository';
import { pipelineRepository } from '@/db/repositories/pipeline-repository';
import { sessionRepository } from '@/db/repositories/session-repository';
import { verificationEvidenceRepository } from '@/db/repositories/verification-evidence-repository';
import { pipelineTemplates } from '@/db/schema/pipeline-templates';
import type {
  NewPipeline,
  NewPipelineNode,
  Pipeline,
  PipelineNodeRow,
  PlanItemRow,
} from '@/db/schema/pipelines';
import { pipelineNodes, pipelines } from '@/db/schema/pipelines';
import { permissionRequests } from '@/db/schema/permissions';
import { getPermissionManager } from '@/security/permissions';
import { approvalSubject, approvedCallOf, flowConsentOf, callFingerprint, gateCommandCalls, routedToolName, withApprovedCalls } from '@/security/approved-calls';
import { approvalWaitRequestId, isApprovalWaitEnded } from '@/core/approval-wait';
import { applyDecisionQaVerdict } from './qa-decision';
import type { ModelConfigEntry } from '@/db/schema/models';
import { getModelRegistry, type ModelRegistry } from '@/models/model-registry';
import { resolveModel } from '@/models/resolve-model';
import { getTopicConfig } from '@/models/topic-config';
import { WorkspaceFS } from '@/security/workspace-fs';
import { coreLogger } from '@/utils/logger';
import { type AuditScopeStage, auditFault, auditVerdictFailure, coverageScope, unaddressedDoubt, uncoveredStages, unmetCriteria } from './audit-coverage';

import { createHandoffContext, formatHandoffChain, HANDOFF_EMIT_INSTRUCTION, type HandoffContext, parseStructuredHandoff, stripHandoffBlock, stripPipelineControlBlocks } from './handoff';
import {
  compileTemplateToGraph,
  edgeId,
  isRetryExhausted,
  type NodeOutcome,
  type PipelineGraph,
  routeExhausted,
  selectEdge,
  validateGraph,
} from './pipeline-graph';
import { paramTemplateVars, resolveRecipeParams } from './recipe-params';
import { stageContractErrors } from './role-contract';
import { getAgentService } from './service';
import { attemptFromVerdict, describeBestAttempt, type QaAttempt, UNMET_CRITERION_PREFIX } from './attempt-ledger';
import { runGit } from '@/core/session-changes';
import {
  buildStagesFromTemplate,
  expandPromptTemplate,
  getPipelineTemplate,
  type StageTemplate,
} from './templates';
import { appendSources, type AgentRole, type CriterionVerdict, ROOT_ROLE, type QAValidationResult } from './types';
import { countChangedFiles, snapshotWorkspace, type WorkspaceSnapshot } from './workspace-snapshot';
import { configuredEvidenceHooks, EVIDENCE_REPAIR_LIMIT, HOOK_SCOPE_NOTE, pinEvidenceRoots, type EvidenceHookResult, evidenceGroundTruth, evidenceRepairFeedback, evidenceSummary, runEvidenceHooks, stageCommandScope } from './evidence-hooks';
import { withSpan } from '@/core/tracing';

/**
 * Coerce an arbitrary value to the enumerated QA confidence (or undefined).
 *
 * Case- and whitespace-insensitive: a model writing `"High"` has stated its
 * confidence, and since the thin-verdict rule now REJECTS a pass with no
 * usable confidence, exact-literal matching would fail an accountable audit
 * over capitalisation.
 */
function normalizeConfidence(v: unknown): QAValidationResult['confidence'] {
  if (typeof v !== 'string') return undefined;
  const s = v.trim().toLowerCase();
  return s === 'high' || s === 'medium' || s === 'low' ? s : undefined;
}
/**
 * Coerce a JSON field to a list of non-empty strings. A model that answers
 * `"nothing"` instead of `["nothing"]` is answering the question, so a bare
 * string is accepted; anything else yields an empty list, which the
 * thin-verdict rule treats as "did not state it".
 */
function normalizeStringList(v: unknown): string[] {
  if (typeof v === 'string') return v.trim() ? [v.trim()] : [];
  if (!Array.isArray(v)) return [];
  return v.map((x) => String(x).trim()).filter(Boolean);
}
/**
 * Coerce a verdict's `criteria` field to entries the gate can match. `met`
 * must be a real boolean — a criterion whose status is unreadable is dropped,
 * so it counts as unreported rather than silently as met.
 */
export function normalizeCriteria(v: unknown): CriterionVerdict[] | undefined {
  if (!Array.isArray(v)) return undefined;
  const list = v.flatMap((x) => {
    const rec = (x ?? {}) as Record<string, unknown>;
    const criterion = typeof rec.criterion === 'string' ? rec.criterion.trim() : '';
    if (!criterion || typeof rec.met !== 'boolean') return [];
    return [{ criterion, met: rec.met, evidence: typeof rec.evidence === 'string' ? rec.evidence.trim() : '' }];
  });
  return list.length > 0 ? list : undefined;
}
/** Pull a stated `confidence: high|medium|low` (JSON or prose) from raw text. */
function parseConfidence(text: string): QAValidationResult['confidence'] {
  const m = text.match(/confidence["\s]*[:=]\s*["']?(high|medium|low)/i);
  return m ? (m[1].toLowerCase() as 'high' | 'medium' | 'low') : undefined;
}

/**
 * Fence tags a verdict block may carry. The contract asks for `json`, and a
 * model that writes `JSON`, `jsonc` or no tag at all has still answered in the
 * asked shape — failing it for the label would spend a repair on nothing. Any
 * other tag (`handoff`, `python`, a pasted shell log) is another block's.
 */
const VERDICT_FENCE_TAG = /^(?:json[c5]?|javascript|js)?$/i;

/** Bodies of the fenced blocks that may hold a verdict, in reply order. */
export function verdictFenceBodies(output: string): string[] {
  const bodies: string[] = [];
  for (const m of output.matchAll(/```[ \t]*([A-Za-z0-9_+-]*)[ \t]*\n?([\s\S]*?)\n?[ \t]*```/g)) {
    if (VERDICT_FENCE_TAG.test(m[1])) bodies.push(m[2].trim());
  }
  return bodies;
}

/** Field names a verdict block uses for each part of the contract, in priority order. */
const VERDICT_KEYS = ['passed', 'verdict', 'status', 'result', 'outcome'];
const ISSUE_KEYS = ['issues', 'blockers', 'problems', 'critical_issues', 'criticalIssues'];
const FEEDBACK_KEYS = ['feedback', 'summary', 'notes', 'rationale', 'reasoning'];
const NOT_CHECKED_KEYS = ['whatIDidNotCheck', 'what_i_did_not_check', 'notChecked', 'not_checked'];
/**
 * Keys a REVIEW writes and a tool payload does not.
 *
 * The split inside `VERDICT_KEYS` and `ISSUE_KEYS` is the useful one. A test
 * runner or a health check answers under `result` or `status`, and lists
 * `issues`; nothing but something rendering a judgement calls its answer a
 * `verdict`, or its list `blockers` / `critical_issues`, or offers
 * `recommendations`. That vocabulary, not the NUMBER of fields present, is what
 * separates a real audit from a pasted payload — `{"result":"success",
 * "issues":[],"summary":"171/171 passed"}` carries three keys and none of them
 * is a judgement.
 */
const AUDIT_VOCAB_KEYS = [
  'verdict',
  'blockers',
  'critical_issues',
  'criticalIssues',
  'recommendations',
  'confidence',
  'certainty',
  ...NOT_CHECKED_KEYS,
];

/** Words a verdict field uses for the two answers. Anything else is not a verdict. */
const PASS_WORDS = /^(pass(ed)?|approve[ds]?|ok|accept(ed)?|green|success(ful)?)$/i;
const FAIL_WORDS = /^(fail(ed)?|reject(ed)?|block(ed)?|deny|denied|needs[-_\s]?work|red)$/i;

/**
 * First key present on the object with a value, in the alias order given.
 *
 * A key present but null or undefined is SKIPPED rather than winning: models
 * routinely emit the whole contract with the fields they did not fill set to
 * null, so `{"passed": null, "verdict": "fail"}` would otherwise read as "no
 * recognisable verdict" and fall through to the prose tier, and
 * `{"issues": null, "blockers": ["…"]}` would silently drop the blockers.
 * A present-and-empty value (`""`, `[]`) is a real answer and still wins.
 */
function pick(obj: Record<string, unknown>, keys: string[]): unknown {
  for (const k of keys) if (obj[k] !== null && obj[k] !== undefined) return obj[k];
  return undefined;
}

/**
 * Read a verdict object that carries the contract under different field names.
 *
 * Returns null unless the object states pass or fail unambiguously — a block
 * with no recognizable verdict field, or one whose value is neither a pass nor
 * a fail word, is NOT a verdict and must not be guessed at. Reported as the
 * `json` tier because that is what it is: a structured answer, held to the
 * structured tier's rules.
 */
export function aliasVerdict(raw: unknown): QAValidationResult | null {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const obj = raw as Record<string, unknown>;
  const stated = pick(obj, VERDICT_KEYS);
  let passed: boolean;
  if (typeof stated === 'boolean') passed = stated;
  else if (typeof stated === 'string' && PASS_WORDS.test(stated.trim())) passed = true;
  else if (typeof stated === 'string' && FAIL_WORDS.test(stated.trim())) passed = false;
  else return null;

  // A verdict word alone is not a verdict, and neither is a verdict word beside
  // ordinary prose. The object must answer something only an AUDIT answers.
  //
  // `feedback` used to count, but `FEEDBACK_KEYS` includes `summary` and
  // `notes`, which any pasted payload has: `{"result": "success", "summary":
  // "12 tests passed"}` from a test runner and `{"status": "ok", "notes":
  // "service up"}` from a health check both satisfied it and were read as
  // PASSING verdicts. Tier 1b runs before the prose tiers, so an auditor that
  // wrote a genuine FAIL in prose and ended its report with a tool-output fence
  // had that FAIL replaced by a pass — which the coverage gate then rejected
  // into the auditor-only retry loop, so the real failure never reached the
  // implementer at all.
  //
  // What-was-not-checked and confidence are AUDIT vocabulary: a tool does not
  // emit them, only something answering this contract does. `issues` is not — a
  // test summary or a linter emits `{"result": "success", "issues": []}` and
  // `{"status": "ok", "issues": []}` just as readily, the same trap one key over
  // from the `summary`/`notes` one.
  //
  // So the bar depends on which way the verdict points, because the two
  // mistakes do not cost the same. Reading a stray payload as a FAIL costs one
  // retry and can only make the gate stricter. Reading one as a PASS overwrites
  // a genuine failure the auditor wrote in prose — this tier runs first — and
  // ships the work. A failing alias may therefore stand on a generic issue list;
  // a passing one must speak audit vocabulary.
  //
  // `issues` PLUS `feedback` used to clear the passing bar, on the reasoning
  // that two incidental keys are less likely than one. They are not: a test
  // runner emits `{"result":"success","issues":[],"summary":"171/171 passed"}`
  // in a single payload and satisfies both halves at once. Counting keys was
  // the wrong axis — two keys a tool carries anyway do not add up to one key
  // only an audit carries. `AUDIT_VOCAB_KEYS` is that axis, and it keeps the
  // shape a real QA stage was measured emitting (`verdict` + `blockers` +
  // `recommendations`) passing while the pasted payload above does not.
  const feedback = pick(obj, FEEDBACK_KEYS);
  const speaksAudit = AUDIT_VOCAB_KEYS.some((k) => obj[k] !== undefined && obj[k] !== null);
  const hasIssues = pick(obj, ISSUE_KEYS) !== undefined;
  const answersAudit = passed ? speaksAudit : speaksAudit || hasIssues;
  if (!answersAudit) return null;

  return {
    passed,
    issues: normalizeStringList(pick(obj, ISSUE_KEYS)),
    feedback: typeof feedback === 'string' ? feedback : '',
    retryCount: typeof obj.retryCount === 'number' ? obj.retryCount : 0,
    confidence: normalizeConfidence(pick(obj, ['confidence', 'certainty'])),
    whatIDidNotCheck: normalizeStringList(pick(obj, NOT_CHECKED_KEYS)),
    criteria: normalizeCriteria(pick(obj, ['criteria', 'acceptanceCriteria', 'acceptance'])),
    source: 'json',
  };
}

/**
 * The retry prompt for a verdict the audit gate REJECTED.
 *
 * The work was judged; it is the report that is unusable. Re-running the audit
 * makes the auditor redo everything it just did — measured 2026-08-21 at ~430k
 * tokens a visit, three visits, the run pool gone and not one plan item
 * finished. Handing the auditor its own report back and asking only for the
 * verdict block costs a fraction of that, and converges, because the model has
 * nothing left to do except answer in the shape it was asked for.
 *
 * The report is re-attached to the corrected block afterwards, so whatever runs
 * next still reads the full audit rather than a bare verdict.
 */
export function qaVerdictCorrectionInput(report: string, reason: string, handsOff = false, acceptance: string[] = []): string {
  return (
    `Your audit REPORT below was rejected — not the work you audited, and not your conclusion. ` +
    `The reason:\n\n${reason}\n\n` +
    `Do NOT re-run the audit, re-read the code, or run any commands: nothing has changed since you ` +
    `wrote this, and your findings stand. Fix ONLY the reported problem and reply with ` +
    // "nothing else" USED to be unconditional, and the handoff instruction was
    // appended underneath it asking for a second block. The code then relied on
    // the model resolving that contradiction in favour of the handoff: a
    // literal reading obeys "nothing else", `previousRaw` comes back empty, and
    // the downstream stage falls back to scraping the re-joined report.
    (handsOff ? `the corrected verdict block and the handoff block, and nothing else` : `the corrected verdict block, nothing else`) +
    `.\n\n` +
    `--- YOUR PREVIOUS REPORT ---\n${report}\n--- END OF REPORT ---\n` +
    // A node with an outgoing edge still owes the next one a handoff. Without
    // this the reply carries none and the downstream stage inherits the
    // PRE-correction handoff out of the re-attached report.
    (handsOff ? HANDOFF_EMIT_INSTRUCTION : '') +
    QA_VERDICT_JSON_INSTRUCTION +
    qaCriteriaInstruction(acceptance)
  );
}

/**
 * How many times one audit round may re-ask its auditor for the verdict block
 * alone before the pipeline stops (`isVerdictRepair`).
 *
 * Separate from the stage's `maxRetries` on purpose: on 2026-08-07 an auditor
 * omitted the block three times in a row and spent the whole retry budget on
 * formatting before the substance was ever re-judged. A repair re-runs nothing
 * — the prompt carries the auditor's own report and asks only for the block —
 * so it costs a short turn, not an audit, and two is plenty: a model that
 * cannot produce the block three times running is not going to on the fourth,
 * and stopping loudly beats paying for a hope.
 */
export const VERDICT_REPAIR_LIMIT = 2;

/**
 * A gate rejection that a verdict repair can fix: no readable block at all, or
 * a block missing a field the contract requires, with every stage in scope
 * accounted for. A coverage rejection is NOT one — that auditor has to go and
 * look again, which only a real re-audit does.
 */
export function isVerdictRepair(verdict: Pick<QAValidationResult, 'auditGateFailed' | 'auditGateReason'>): boolean {
  return verdict.auditGateFailed === true && (verdict.auditGateReason === 'unparseable' || verdict.auditGateReason === 'report');
}

/** A stage's gate command, and the stage scope a plan or stage approval grants it in. */
export interface PipelineGate { command: string; nodeKey: string; hostServices: boolean }

/**
 * The run's gate commands: each stage's `verifyCommand`, resolved from the
 * run's description and parameters, so a plan or stage approval can name them
 * (#12). One that depends on a stage's output is unknown before it and is left
 * out. Each is granted only to its own stage (`approved-calls.ts`).
 */
export function pipelineGateCommands(
  stages: Array<Pick<StageTemplate, 'verifyCommand' | 'hostServices'> & { nodeKey: string }>,
  vars: Record<string, string>,
): PipelineGate[] {
  return stages.flatMap(stage => {
    const command = stage.verifyCommand ? expandPromptTemplate(stage.verifyCommand, vars).trim() : '';
    return command && !command.includes('{{') ? [{ command, nodeKey: stage.nodeKey, hostServices: stage.hostServices === true }] : [];
  });
}

/**
 * Does this step's sign-off approve itself on this run? Only when the template
 * says so (`autoApproveUnattended`) AND nobody can be asked: an attended run
 * always asks.
 */
export function approvesUnattended(context: Pick<AgentContext, 'attended' | 'metadata'> & Partial<Pick<AgentContext, 'userId' | 'workspaceId' | 'space' | 'trigger'>>, stage: { autoApproveUnattended?: boolean } | undefined): boolean {
  return !!context.userId && hasPipelineAutonomy({ ...context, userId: context.userId }) || context.metadata?.approvedRunGates === true || stage?.autoApproveUnattended === true && context.attended === false;
}

/** The approval ran out (timed out, expired) rather than being answered no. */
function unansweredApproval(approval: { response?: string; reason?: string }): boolean {
  return !approval.response && /timed out|expired/i.test(approval.reason ?? '');
}

function gateNote(gates: PipelineGate[]): string {
  const commands = [...new Set(gates.map(gate => gate.command))];
  return commands.length
    ? `\n\nApproving also lets ${commands.length === 1 ? 'this gate command' : 'these gate commands'} run without asking in ${gates.length === 1 ? 'its stage' : 'their stages'} for the rest of this run: ${commands.map(command => `\`${command}\``).join(', ')}.`
    : '';
}

/**
 * Prepended to a stage attempt re-run with what it said before it was
 * interrupted: progress, clearly not a finished result.
 */
export function incompleteAttemptNote(text: string): string {
  return 'INCOMPLETE — this stage attempt was interrupted before it finished. What it had reported so far ' +
    '(progress only, not a result; check the workspace for what actually happened before relying on it, ' +
    'and do not repeat side effects that already took place):\n' +
    `<incomplete-output>\n${stripPipelineControlBlocks(text).slice(-8000)}\n</incomplete-output>`;
}

/** Prepended to a stage re-run after its blocked call was approved (#20). */
export function approvedResumeNote(subject: string | null): string {
  return `The approval this stage was waiting on was granted${subject ? `: \`${subject}\` may run now` : ''}. ` +
    'If this conversation already holds your earlier work on this task, continue from where you stopped; do not redo finished steps.';
}

/**
 * Run a stage's `verifyCommand` and render the result as fact for the auditor.
 *
 * Reuses `command_exit_zero` rather than spawning anything itself: that scorer
 * already owns every constraint a command from a template needs to satisfy —
 * argv only through `tokenizeSafe`, the shell tool's own content policy, the
 * operator's permission decision through `routeApproval`, a workspace-resolved
 * cwd and a hard timeout. A second executor beside it would be a second set of
 * those rules to keep in step, and the one that drifts is the one nobody reads.
 *
 * Never throws. A verify command that cannot run is worth saying out loud in
 * the auditor's input — it is a fact about the run — and is not worth failing
 * the stage over before anyone has looked at the work.
 */
export async function runStageVerifyCommand(
  command: string,
  ctx: Pick<AgentContext, 'sessionId' | 'workspaceId' | 'space'> & { userId?: string; role: string; toolIds?: string[]; hostServices?: boolean;
    /** Run in this tree instead of the session workspace: a pipeline lane's own worktree, or the run branch after a merge. */
    cwd?: string },
): Promise<string> {
  const canRunCommands = (ctx.toolIds ?? []).includes('shell');
  if (!canRunCommands) {
    return `VERIFY COMMAND (from the pipeline, not the model): \`${command}\`\nENVIRONMENT BLOCKED: Not run — this stage does not hold the shell tool. Judge the work on what you can read.`;
  }
  try {
    const { runScorers } = await import('@/core/swarm/scorers');
    // The command runs where the stage's agents work (`stageCommandScope`).
    const scope = await stageCommandScope(ctx);
    // A stage naming a space without its scope is refused outright: never
    // run as personal, and the auditor is told it failed rather than left to
    // judge without it.
    if (scope.refused) {
      return `VERIFY COMMAND (run by the pipeline, not by you): \`${command}\`\nRESULT: FAILED.\n${scope.refused}\n\nThat is the ground truth for this stage. Do not re-run it to check; explain it.`;
    }
    // Inside a lane, the command is one of the lane's processes (`lane-teardown.ts`).
    const lane = laneScope.getStore();
    const laneVars = lane ? { laneEnv: { OCTIPUS_LANE_ID: lane.itemId, OCTIPUS_LANE_WORKTREE: lane.worktree.path } } : {};
    const outcome = await runScorers([{ kind: 'command_exit_zero', command }], { output: '', notes: '' },
      { ...(ctx.cwd ? { ...scope.scorer, cwd: ctx.cwd, workspaceRoot: ctx.cwd } : scope.scorer), ...laneVars });
    const failure = outcome.failures[0];
    if (failure && stageEnvironmentReason(failure.reason)) return `ENVIRONMENT BLOCKED: ${failure.reason}`;
    return failure
      ? `VERIFY COMMAND (run by the pipeline, not by you): \`${command}\`\nRESULT: FAILED.\n${failure.reason}\n\nThat is the ground truth for this stage. Do not re-run it to check; explain it.`
      : `VERIFY COMMAND (run by the pipeline, not by you): \`${command}\`\nRESULT: exit 0.\n\nThat is the ground truth for this stage. You do not need to run it again — judge whether it is SUFFICIENT evidence for the work claimed.`;
  } catch (err) {
    return `VERIFY COMMAND (from the pipeline): \`${command}\`\nENVIRONMENT BLOCKED: Could not be run: ${(err as Error).message}.`;
  }
}

/**
 * Appended to `qa_validation` stages so they emit a machine-readable verdict
 * `parseQAResult`'s strict-JSON tier (1) consumes — instead of relying on the
 * prose-verdict fallback (`parseProseVerdict`, tier 3) to recover PASS/FAIL from
 * free text (Phase B2). Kept as a runtime injection so it reaches ad-hoc
 * pipelines and existing installs, not only reseeded templates.
 *
 * Shows the shape with PLACEHOLDER values and no ```json fence: if this text is
 * echoed, `parseQAResult` scans every fenced block for one that parses with a
 * boolean `passed`, and would otherwise read the example as the verdict (the B3
 * anti-echo lesson). `<true|false>` parses as neither JSON nor the inline regex.
 * `parseProseVerdict` stays as the loud fallback until eval proves the JSON path
 * fires on 100% of QA stages — its deletion is deferred (follow-ups plan B2).
 */
export const QA_VERDICT_JSON_INSTRUCTION = `

---
QA VERDICT (required) — append your verdict now, as a fenced code block tagged \`json\` (three backticks then the word json) containing ONLY an object of this shape, with YOUR values in place of the placeholders:

    {
      "passed": <true|false>,
      "confidence": <"high"|"medium"|"low">,
      "issues": [<one short string per blocking issue; [] when none>],
      "feedback": <one paragraph that NAMES each stage you audited and what you checked about it>,
      "whatIDidNotCheck": [<one short string per thing you did not verify; never empty on a pass — "nothing, the change is trivial" is a valid entry>]
    }

\`passed\` is false if ANY critical or major issue remains. An honest \`"low"\` confidence is welcome — it routes follow-up work rather than counting against you. A pass whose \`feedback\` does not account for the stages it covers is rejected and re-run.

Long gates (whole test suites, race tests, compose builds) need shell__run timeout of at least 1800000 ms; run them one after another, not in parallel; in a stage shorter limits are raised to that floor. A command killed by its own timeout is not an environment block. It may leave partial effects: inspect them before retrying with a larger timeout. Further commands require recovery review unless the user-approved run profile explicitly enables allowTimedOutCommands and covers that exact call. Size limits generously instead of retrying short ones. If a required gate cannot run because a toolchain, test database or Docker socket is unavailable, include the exact command and error in issues and say ENVIRONMENT BLOCKED. Do not classify an unavailable environment as a code defect or invent a pass. The pipeline pauses for repair.

Emit the block exactly once, as the LAST thing in your reply (after the handoff block, when one is asked for). A pass/fail status line in your prose report does NOT replace the block.`;

/**
 * The same contract, stated up front. Position is the fix: on the 2026-08-07
 * run the auditor omitted the verdict block three times in a row with the
 * instruction appended *after* a ~3000-word prompt, so all three retries went
 * on formatting and the substance was never re-judged. Stating the requirement
 * before the work — and again after it — is the cheapest lever available, and
 * it changes what is asked for rather than what the gate will accept.
 *
 * Deliberately carries no ```json fence and no literal `"passed": true` for the
 * same anti-echo reason as the instruction itself: `parseQAResult` scans every
 * fenced block for one that parses with a boolean `passed`, so an echoed
 * example would be read as the verdict. The placeholder shape (`<true|false>`)
 * parses as neither JSON nor the inline regex, so echoing it is inert.
 */
export const QA_VERDICT_JSON_LEAD = `OUTPUT CONTRACT — read this first.

Your reply MUST END with a fenced \`json\` verdict block. A report without one is not accepted: you will be asked again for the block alone, and if it still does not come the pipeline stops at this stage, so writing a thorough report and forgetting the block can fail the whole run. The field list is repeated at the end of this message.

---

`;

/**
 * Wrap a QA stage's input in the verdict contract — stated before the work and
 * specified after it. One chokepoint for every injection site (initial pass,
 * implementation retry, auditor-only re-run) so a retried auditor can never be
 * asked for something different from a first-pass one.
 */
export function withQaVerdictContract(input: string, rejection?: string, acceptance: string[] = []): string {
  return (
    QA_VERDICT_JSON_LEAD +
    (rejection ? `YOUR PREVIOUS VERDICT WAS REJECTED — ${rejection}\n\n---\n\n` : '') +
    input +
    QA_VERDICT_JSON_INSTRUCTION +
    qaCriteriaInstruction(acceptance)
  );
}

/**
 * The per-item acceptance criteria, as the extra verdict field that accounts
 * for them. Empty when the item has none, so a pipeline without criteria sees
 * exactly the contract it always did. Placeholders again, no literal
 * `"met": true`, for the same anti-echo reason as the main instruction.
 */
export function qaCriteriaInstruction(acceptance: string[]): string {
  if (acceptance.length === 0) return '';
  return `

ACCEPTANCE CRITERIA for this item — your verdict object MUST also carry a "criteria" array with ONE entry per criterion below, in this order:

    "criteria": [{ "criterion": <the criterion>, "met": <true|false>, "evidence": <what you ran or read to decide: a command and its exit code, a file:line> }]

${acceptance.map((c, i) => `${i + 1}. ${c}`).join('\n')}

A criterion you could not check is "met": false with the reason as its evidence. \`passed\` is false if ANY criterion is not met.`;
}

/**
 * The stages an auditor at `qaIndex` is accountable for.
 *
 * Two ways in, and they are deliberately different:
 * - it DECLARED it produces artifacts (the coverage rule). Declared, never
 *   inferred from the stage name — a `Research & Discovery` stage legitimately
 *   produces nothing and must not be gated for coverage.
 * - it handed off saying its own confidence was `low` (the doubt rule), which
 *   applies whether or not it wrote anything. A shaky architecture stage is
 *   exactly the doubt that would otherwise be inherited in silence.
 *
 * Confidence comes from each stage's handoff block, keyed by STAGE INDEX. A
 * pipeline recipe may legitimately reuse a stage name (nothing enforces
 * uniqueness on imported recipes), and keying by name would let a later
 * occurrence's confidence overwrite an earlier one's — losing real doubt in one
 * direction and inventing it in the other. A stage that emitted no handoff
 * simply carries no confidence: a missing signal, not a low one.
 */
export function auditScopeBefore(
  qaIndex: number,
  names: string[],
  producesArtifacts: Array<boolean | undefined>,
  confidenceByIndex: Map<number, 'high' | 'medium' | 'low'> = new Map(),
): AuditScopeStage[] {
  const scope: AuditScopeStage[] = [];
  for (let k = 0; k < qaIndex && k < names.length; k++) {
    const confidence = confidenceByIndex.get(k);
    if (producesArtifacts[k] || confidence === 'low') {
      scope.push({ name: names[k], producesArtifacts: !!producesArtifacts[k], confidence });
    }
  }
  return scope;
}

/** Each stage's self-reported handoff confidence, keyed by stage index. */
export function handoffConfidenceByStage(chain: HandoffContext[]): Map<number, 'high' | 'medium' | 'low'> {
  const byIndex = new Map<number, 'high' | 'medium' | 'low'>();
  for (const handoff of chain) {
    const index = handoff.from.stageIndex;
    if (typeof index === 'number' && handoff.confidence) byIndex.set(index, handoff.confidence);
  }
  return byIndex;
}

/** Which models this run's builders used, and whether the same-model notice has been given. */
export interface ReviewModelLedger {
  builders: Set<string>;
  warned: boolean;
}

/**
 * Record a stage's model and decide whether an auditor is reviewing on a
 * builder's model. Returns that model id the FIRST time it happens in a run
 * (one notice per run, not one per item), else null. Pure apart from the
 * ledger it is handed.
 */
export function noteReviewModel(
  ledger: ReviewModelLedger,
  model: string | undefined,
  stage: { auditor: boolean; builder: boolean },
): string | null {
  if (!model) return null;
  if (stage.auditor) {
    if (ledger.warned || !ledger.builders.has(model)) return null;
    ledger.warned = true;
    return model;
  }
  if (stage.builder) ledger.builders.add(model);
  return null;
}

/**
 * Where an attempt can be found again: the short HEAD, marked when the
 * judged work was not (all) committed — the commit alone would not bring it
 * back, and saying otherwise sends a person to the wrong place. Undefined
 * outside git.
 */
async function workspaceHead(root: string | null, context?: AgentContext): Promise<string | undefined> {
  if (!root) return undefined;
  if (context && executionEnvironmentFor(context)?.backend === 'ssh') {
    const head = await (await import('@/tools/filesystem/environment-operations')).remoteFilesystemOperation('git_head', {}, context);
    return typeof head === 'string' ? head : undefined;
  }
  const res = await runGit(root, ['rev-parse', '--short', 'HEAD']);
  const head = res.ok ? res.stdout.trim() : '';
  if (!head) return undefined;
  const status = await runGit(root, ['status', '--porcelain', '--untracked-files=no']);
  return status.ok && status.stdout.trim() ? `${head} plus uncommitted changes` : head;
}

/**
 * Resolve a model NAME (a row name or a provider model id) the way an explicit
 * choice resolves (coworking spec §8.2): only to a row the pipeline's owner may
 * see — an install/org row or their own personal row. With no owner (a system
 * pipeline), install rows only.
 */
async function resolveNamedModel(
  name: string,
  userId: string | undefined,
  registry: ModelRegistry,
): Promise<ModelConfigEntry | null> {
  if (userId) return resolveModel({ userId, name });
  const byName = await registry.getModel(name);
  if (byName && !byName.ownerUserId) return byName;
  return registry.getModelByModelId(name);
}

/** A stage's model: provider id plus the row it came from (spec §8.1). */
interface StageModel {
  modelId: string;
  name: string;
  provider?: string;
}

/**
 * The model a pipeline stage actually runs on, in order of precedence:
 *
 *   1. the lane's `executorModel`, but ONLY for a stage that DECLARED itself
 *      `mechanical` (the pipeline's planner→executor split — see
 *      `PipelineStepConfig.mechanical`). A plan-less stage skips this branch
 *      entirely, exactly as a plan-less swarm child does
 *   2. the topic's primary binding — the owner's personal binding first, then
 *      the install's (spec §8.2)
 *
 * Every spawn a stage can make — first pass, implementation retry, auditor
 * re-run — resolves through here, so a retry can never silently land on a
 * different model than the attempt it is repeating.
 *
 * Fails loud on a misconfigured `executorModel` rather than quietly falling
 * back to the primary: a typo that silently costs full price is the failure
 * this whole declaration exists to end.
 */
export async function resolveStageModel(
  declared: { model?: string; mechanical?: boolean } | undefined,
  topic: string,
  userId: string | undefined,
  registry: ModelRegistry,
): Promise<StageModel | undefined> {
  // Legacy recipes may still carry model pins. Topic configuration is authoritative.

  const executorName = declared?.mechanical ? getTopicConfig(topic).executorModel : null;
  if (executorName) {
    const executor = await resolveNamedModel(executorName, userId, registry);
    if (!executor) {
      throw new Error(
        `Topic '${topic}' has executorModel '${executorName}' but no such model is registered. ` +
          `Fix it on the Topics page or clear the executor binding.`,
      );
    }
    coreLogger.info(
      { topic, executorModel: executor.modelId },
      'Mechanical pipeline stage routed to the lane executorModel (cheap executor path)',
    );
    return { modelId: executor.modelId, name: executor.name, provider: executor.provider };
  }

  const bound = await resolveModel({ userId, topic });
  return bound ? { modelId: bound.modelId, name: bound.name, provider: bound.provider } : undefined;
}

/**
 * The pipeline-pool decision, pure so it is directly testable.
 *
 * Returns the failure summary when the run has spent its pool, else null. A
 * pool of 0 disables the bound, and the comparison is `>=` because the pool is
 * a ceiling on what a run may spend, not on what it may have spent before its
 * last node.
 */
export function poolExhaustedSummary(pool: number, spent: number, nextNodeName: string): string | null {
  if (pool <= 0 || spent < pool) return null;
  return (
    `Pipeline exhausted its ${pool.toLocaleString()}-token pool (${spent.toLocaleString()} spent) ` +
    `before "${nextNodeName}". Raise tokenBudget on resume_pipeline to continue. This is this run's saved pool, separate from the daily cap. ` +
    'An admin can change the default agent.pipelineTokenBudget in Settings → System → Advanced configuration → Agent; changing the default does not replace a saved run budget.'
  );
}

/**
 * Whether passing evidence still describes the work after a stage ran.
 *
 * A stage that may change files makes it stale. A read-only one cannot (its
 * snapshot gate enforces it), but only while that snapshot could see the
 * workspace: when it could not (no workspace root, a remote environment, a
 * truncated walk) nothing enforced it, so it counts as having written.
 */
export function evidenceAfterStage(state: 'stale' | 'passed', readOnly: boolean, observed: boolean): 'stale' | 'passed' {
  return readOnly && observed ? state : 'stale';
}

/** What a stage said it was for. Both flags are opt-in declarations from the
 *  template — never inferred from a stage's name or its prompt wording. */
export interface StageDeclaration {
  producesArtifacts?: boolean;
  runsCommands?: boolean;
  readOnly?: boolean;
}

/**
 * The evidence-gate decision, with no IO so it is directly testable.
 *
 * Returns the failure reason when a stage did demonstrably none of what it
 * DECLARED it was for, else null (= let the stage complete). Two declarations,
 * checked independently — a stage may make either, both, or neither.
 *
 * **`producesArtifacts`** — TWO signals, and either one showing work is enough:
 *
 * - `counters.filesChanged` — file-mutating TOOL calls. Blind to anything
 *   written through `shell__run` (heredoc, `sed -i`, a generator).
 * - `filesTouched` — files that actually differ on disk across the stage
 *   (`workspace-snapshot.ts`). Blind to which tool did it, which is the point,
 *   but sees the whole workspace including a concurrent pipeline's writes.
 *
 * Requiring only one is deliberate. Each is blind where the other sees, so an
 * AND would fail every stage that used only the tool the other signal misses —
 * which is precisely the false positive this gate had: a real `Implement Fix`
 * stage rewrote two files through the shell and was failed for "changed 0 files".
 *
 * **`runsCommands`** — a stage whose purpose is to EXECUTE (run the suite, the
 * linter, the build) and which ran zero commands did not do its job, however
 * confident its prose. This is the "declared purpose vs receipt" check: a
 * Testing agent that announced it could not run shell, simulated the run, and
 * reported "18 passed, 0 failed" was previously accepted because nothing
 * compared its honest `commandsRun: 0` against what the stage was for.
 *
 * `counters` here are the STAGE's, not one worker's — `stageCounters()` folds in
 * every swarm child, so a stage that delegated its shell work still counts it.
 *
 * "We could not measure" always passes, for every signal:
 * - `counters === null` — the worker exposed no tally (a CLI worker, say).
 * - `filesTouched === null` — no usable snapshot (root unreadable, tree too big).
 * Failing a run we merely failed to observe is the worse error: it fails work
 * that actually succeeded. The gate only bites when a signal is present AND says
 * nothing happened.
 */
export function stageEvidenceFailure(
  declared: StageDeclaration,
  counters: SideEffectCounters | null,
  filesTouched: number | null = null,
): string | null {
  const reasons: string[] = [];

  // Read-only is judged on the SNAPSHOT alone, so it is checked BEFORE the
  // no-counters bail-out below. `filesChanged` counts only file-mutating tools,
  // and the whole failure this catches came through the shell, invisible to it.
  // `null` (no snapshot) is unknown, so it passes.
  //
  // This used to sit after `if (counters === null) return null`, which made it
  // unreachable for exactly the workers that need it most: a CLI worker keeps
  // no tally, so every CLI stage skipped the rule while the snapshot already
  // held the answer. Measured 2026-08-08 on a seven-stage CLI run — QA
  // Validation is declared read-only, the snapshot recorded `filesTouched: 2`,
  // it left a `test_bug.py` probe beside the product and handed back the
  // deliverable modified and uncommitted, and the gate passed it.
  if (declared.readOnly && filesTouched !== null && filesTouched > 0) {
    reasons.push(
      `changed ${filesTouched} file(s) in a read-only stage — it was asked to inspect and report, ` +
        `and a validator that edits what it is validating has invalidated its own verdict`,
    );
  }

  // Everything below needs the worker's own tally. No tally is "we could not
  // measure", never "it did nothing" — failing work that actually succeeded is
  // the worse error.
  if (counters === null) return reasons.length === 0 ? null : reasons.join('; and ');

  if (declared.producesArtifacts && !(filesTouched !== null && filesTouched > 0) && counters.filesChanged === 0) {
    // Name which evidence was actually consulted, so a failure is auditable
    // without re-running it: "0 files" from counters alone is a much weaker claim
    // than "0 files, and the workspace is byte-identical".
    const onDisk = filesTouched === null ? 'no workspace snapshot' : 'workspace unchanged on disk';
    reasons.push(
      `changed 0 files (${counters.toolCalls} tool calls, ${counters.commandsRun} commands, ` +
        `${counters.toolErrors} tool errors; ${onDisk})`,
    );
  }

  if (declared.runsCommands && counters.commandsRun === 0) {
    reasons.push(
      `ran 0 commands (${counters.toolCalls} tool calls, ${counters.toolErrors} tool errors) — ` +
        `a stage that verifies by executing cannot have executed nothing`,
    );
  }

  return reasons.length === 0 ? null : reasons.join('; and ');
}

/**
 * The declaration a verdict-CORRECTION visit is judged against.
 *
 * `qaVerdictCorrectionInput` tells the auditor to run nothing, re-read nothing
 * and change nothing: the work already stands, only the report's shape is
 * wrong. The stage's own declaration still says `runsCommands` — `QA
 * Validation` and `Verify Fix` both declare it — so the evidence gate then
 * fails the visit for doing exactly what it was told, and a failed gate aborts
 * the whole pipeline. The cheap correction path killed the run it exists to
 * rescue.
 *
 * Only the do-something declarations are cleared, and only for this one visit;
 * the stage's own declaration is untouched and a later re-audit is gated in
 * full. `readOnly` is deliberately KEPT, and is the one that should still bite:
 * a correction that edits the code it already judged has invalidated the very
 * verdict it is correcting.
 */
export function correctionDeclaration<T extends StageDeclaration & { producesPlan?: boolean }>(declared: T): T {
  return { ...declared, producesArtifacts: false, runsCommands: false, producesPlan: false };
}

/**
 * Is this the last plan item the loop will visit?
 *
 * Asked of a project-wide verify command on a `loopOverPlan` auditor: `npm
 * test` run against item 1 of 10 fails for the nine nobody has written yet, and
 * that exit code would reach the auditor labelled ground truth. Ordinal rather
 * than count, because `plan__add_items` can extend the plan mid-run.
 */
export function isFinalPlanItem(items: Array<{ ordinal: number; status?: string }>, current: { ordinal: number }): boolean {
  return !items.some((i) => i.ordinal > current.ordinal && i.status !== 'done' && i.status !== 'skipped');
}

/**
 * Everything the graph walker carries that no table already holds.
 *
 * Node outputs, plan items and edge traversal totals are durable on their own
 * rows; this is the rest — where the cursor is, what the next node will read,
 * which QA feedback is in flight, and the per-item counters the loop resets.
 * Serialized into one `pipeline_checkpoints.state` at every node boundary,
 * which is what makes pause/resume and rewind-to-node the same mechanism.
 */
class StageContractError extends Error {}
class StageReadOnlyViolation extends Error {}

/** What a parked stage waits on, as `get_pipeline_status` reports it (#24). */
export type { PendingStageApproval } from '@/shared/pipeline-approval';

export interface WalkState {
  qaAttempts?: Record<string, QaAttempt[]>;
  contractRetries?: Record<string, number>;
  /** Verdict repairs spent in the current audit round, keyed like `contractRetries`. */
  verdictRepairs?: Record<string, number>;
  /** Trips back to the working stage spent on failing evidence hooks, keyed like `contractRetries`. */
  evidenceRepairs?: Record<string, number>;
  /**
   * Set on the checkpoint taken when the end-of-run evidence check paused: a
   * resume runs that check again, and no stage.
   */
  finalEvidence?: { nodeKey: string };
  contractFeedback?: string;
  cursor: string;
  previousOutput: string;
  handoffChain: HandoffContext[];
  pipelineSources: string[];
  /** Per-edge traversal counts, keyed by `edgeId`. Reset per plan item. */
  traversals: Record<string, number>;
  /** Handoff-chain length when each loop was entered. */
  loopMarks: Record<string, number>;
  pendingFeedback: Record<string, QAValidationResult>;
  judgedContext: Record<string, string>;
  pendingRejection?: string;
  /** The rejected report itself, so the retry corrects it instead of redoing it. */
  rejectedReport?: string;
  currentItemId: string | null;
  steps: number;
  /**
   * The attempt at `cursor` this checkpoint was taken for. A resume reuses it,
   * so an interrupted attempt continues its vendor CLI conversation; a new
   * plan item, a retry or a rewind starts a new one.
   */
  attemptId?: string;
  /** What that attempt said before it was interrupted (`incompleteAttemptNote`). */
  partial?: StagePartial;
}

/** An interrupted stage attempt's output so far, kept apart from any finished output. */
export interface StagePartial { attemptId: string; itemId: string | null; text: string; at: string }

/** JSON form of a walk state. Plain data — `Map`s are already objects here. */
export function serializeWalk(state: WalkState): Record<string, unknown> {
  return { ...state } as unknown as Record<string, unknown>;
}

/**
 * Read a stored state back, or `null` when it is not one.
 *
 * Defensive on purpose: a checkpoint is user-editable (that is the point of
 * "inspect state, edit it, resume"), and a walk resumed from a malformed
 * snapshot would fail somewhere far from the cause.
 */
export function hydrateWalk(raw: unknown): WalkState | null {
  if (!raw || typeof raw !== 'object') return null;
  const r = raw as Record<string, unknown>;
  if (typeof r.cursor !== 'string' || !r.cursor) return null;
  const record = <T>(v: unknown): Record<string, T> =>
    v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, T>) : {};
  const list = <T>(v: unknown): T[] => (Array.isArray(v) ? (v as T[]) : []);
  const handoffChain: HandoffContext[] = [];
  for (const value of list<unknown>(r.handoffChain)) {
    if (!value || typeof value !== 'object') return null;
    const handoff = value as Record<string, unknown>;
    if (!(handoff.timestamp instanceof Date) && typeof handoff.timestamp !== 'string') return null;
    const timestamp = new Date(handoff.timestamp);
    if (!Number.isFinite(timestamp.getTime())) return null;
    handoffChain.push({ ...handoff, timestamp } as unknown as HandoffContext);
  }
  return {
    cursor: r.cursor,
    contractRetries: record<number>(r.contractRetries),
    verdictRepairs: record<number>(r.verdictRepairs),
    evidenceRepairs: record<number>(r.evidenceRepairs),
    ...(r.finalEvidence && typeof (r.finalEvidence as { nodeKey?: unknown }).nodeKey === 'string'
      ? { finalEvidence: { nodeKey: (r.finalEvidence as { nodeKey: string }).nodeKey } } : {}),
    contractFeedback: typeof r.contractFeedback === 'string' ? r.contractFeedback : undefined,
    previousOutput: typeof r.previousOutput === 'string' ? r.previousOutput : '',
    handoffChain,
    pipelineSources: list<string>(r.pipelineSources),
    ...(r.qaAttempts ? { qaAttempts: record<QaAttempt[]>(r.qaAttempts) } : {}),
    traversals: record<number>(r.traversals),
    loopMarks: record<number>(r.loopMarks),
    pendingFeedback: record<QAValidationResult>(r.pendingFeedback),
    judgedContext: record<string>(r.judgedContext),
    pendingRejection: typeof r.pendingRejection === 'string' ? r.pendingRejection : undefined,
    rejectedReport: typeof r.rejectedReport === 'string' ? r.rejectedReport : undefined,
    currentItemId: typeof r.currentItemId === 'string' ? r.currentItemId : null,
    steps: typeof r.steps === 'number' && r.steps >= 0 ? r.steps : 0,
    attemptId: typeof r.attemptId === 'string' && r.attemptId ? r.attemptId : undefined,
    partial: isStagePartial(r.partial) ? r.partial : undefined,
  };
}

function isStagePartial(value: unknown): value is StagePartial {
  const p = value as StagePartial | null;
  return !!p && typeof p === 'object' && typeof p.attemptId === 'string' && typeof p.text === 'string'
    && (p.itemId === null || typeof p.itemId === 'string') && typeof p.at === 'string';
}

/**
 * The plan item a lane walk is running (`runItemLanes`). Inside it, a write
 * that would pause or fail the whole run (`updatePipeline` with status
 * `paused`/`failed`) is recorded as this lane's block instead (R5), and the
 * run's status, summary and current node stay the run's.
 */
interface LaneScope {
  pipelineId: string;
  itemId: string;
  worktree: LaneWorktree;
  /** What stopped this lane: the summary its pause or failure would have written. */
  block?: string;
  /** Set when the body reached the loop head again: the item passed. */
  passed?: { output: string };
  /** This lane is the one holding the run's approval prompt (`laneApprovalTurn`). */
  holdsApproval: boolean;
  progress: (patch: Partial<Pick<LaneState, 'stage' | 'walk' | 'queueReason'>>) => Promise<void>;
}
/** Exported for the lane tests, which drive a lane's metadata writes directly. */
export const laneScope = new AsyncLocalStorage<LaneScope>();
/** One approval prompt per run at a time: lanes queue for it, and only the asking lane waits. */
const laneApprovals = new Map<string, Semaphore>();
/** How often the lane loop re-reads the plan and the run settings when nothing else wakes it. */
const LANE_POLL_MS = 1_000;
/** Metadata keys a stale walker copy never overwrites (`updatePipeline` keepStored). */
const RUN_KEPT = ['tokenBudget', 'tokensByItem'];

export class PipelineManager {
  private get db() { return getDb(); }

  /**
   * Pipelines this process is walking right now.
   *
   * The status column is the cross-process guard; this is the same-process one,
   * because a status write and a second `resume` can interleave between them.
   * Two walkers on one pipeline pay for every remaining node twice.
   */
  private readonly walking = new Set<string>();
  private readonly controllers = new Map<string, AbortController>();
  private readonly signals = new Map<string, AbortSignal>();

  /**
   * Create a pipeline from a template type and start it.
   */
  async createAndRun(
    rootAgentId: string,
    sessionId: string,
    userId: string,
    title: string,
    type: string,
    description: string,
    context: AgentContext,
    options?: {
      maxRetries?: number;
      permissionProfile?: unknown;
      params?: Record<string, unknown>;
      /** Plan items that may run at once (parallel lanes). Default: the template's, else 1 (serial). */
      maxParallelItems?: number;
      /**
       * Called once the graph and initial checkpoint exist, before any stage runs.
       *
       * A REST caller needs the id NOW — the run itself takes minutes, and a
       * POST that blocks that long is a timeout waiting to happen. With this
       * the route can answer `{ pipelineId }` and let the run continue in the
       * background, where `GET /pipelines/:id` follows it.
       */
      onCreated?: (pipelineId: string) => void;
    },
  ): Promise<{ pipelineId: string; result: string }> {
    // In a space a pipeline's stages write: the role must allow it (§5.6).
    // Its stages inherit the space, trigger and funding from `context`.
    if (context.space && !can(context.space.role, 'run_agent_write')) {
      throw new SpaceError('forbidden_role', `Your role (${context.space.role}) cannot start a pipeline in this space`);
    }
    // Scoped to the caller: a bare template NAME must resolve to the same row
    // the caller was authorized against (see `getPipelineTemplate`).
    const template = await getPipelineTemplate(type, userId);
    if (options?.maxParallelItems !== undefined && (!Number.isInteger(options.maxParallelItems) || options.maxParallelItems < 1 || options.maxParallelItems > 32)) {
      throw new Error('maxParallelItems must be an integer between 1 and 32');
    }
    if (options?.maxRetries !== undefined && (!Number.isInteger(options.maxRetries) || options.maxRetries < 0 || options.maxRetries > 10)) {
      throw new Error('maxRetries must be an integer between 0 and 10');
    }
    // Override maxRetries if provided
    if (options?.maxRetries != null) {
      for (const stage of template.stages) {
        stage.maxRetries = options.maxRetries;
      }
    }
    // Resolve + validate recipe parameters against the template's typed defs
    // (fail loud on missing-required / unknown / type-mismatch). Substituted
    // into stage prompts as {{param.<key>}}.
    const paramVars = paramTemplateVars(resolveRecipeParams(template.parameters, options?.params ?? {}));
    const built = buildStagesFromTemplate(template, description);

    // Compile the template into an execution graph and REFUSE to run a bad one.
    // Every defect `validateGraph` catches (unreachable node, unbounded cycle)
    // is an infinite loop or silently skipped work at runtime, and both are
    // vastly more expensive to discover halfway through a paid run.
    const graph = compileTemplateToGraph(template.stages);
    const graphErrors = [...validateGraph(graph), ...stageContractErrors(template.stages)];
    if (graphErrors.length > 0) {
      throw new Error(
        `Pipeline template "${type}" does not compile to a runnable graph: ${graphErrors.join('; ')}`,
      );
    }

    const companionDelegation = await (await import('@/core/companion/permissions')).companionGoalProfile(context);
    const requestedProfile = options?.permissionProfile === undefined ? undefined : proposedPipelinePermissionProfileSchema.parse(options.permissionProfile);
    if (requestedProfile) {
      const session = await sessionRepository.findById(sessionId);
      if (!session) throw new Error('Pipeline session not found');
      // Stage shells accept the server-configured additional repositories too.
      const fs = WorkspaceFS.forSession(session, { space: context.space ?? null }, { extraAllowedPrefixes: getConfig().workspace.additionalPaths });
      for (const repo of [requestedProfile.repoPath, ...requestedProfile.repoPaths]) fs.resolve(repo);
    }
    const originPlan = (await sessionRepository.findById(sessionId))?.metadata?.workPlan;
    const linkedPlan = originPlan ? workPlanStateSchema.parse(originPlan).current : null;
    const pipeline = await pipelineRepository.create({
      rootAgentId,
      sessionId,
      userId,
      // The run's workspace (a space's in a space), read back on resume.
      workspaceId: context.workspaceId ?? null,
      title,
      type,
      description,
      status: 'running',
      currentNodeKey: graph.entryKey,
      // The user's value wins; a template may set a default; else serial (R8).
      maxParallelItems: options?.maxParallelItems
        ?? template.stages.find(stage => stage.loopOverPlan && typeof stage.maxParallelItems === 'number')?.maxParallelItems ?? 1,
      // Kept so a resume in another process can rebuild the same prompts. The
      // template is re-read by `type`; the params were only ever in memory.
      metadata: {
        // What started the run, so a resume re-resolves the same scope.
        workPlanId: linkedPlan?.id,
        sourcePlanDetails: linkedPlan && !linkedPlan.sourcePipelineId ? linkedPlan.details : undefined,
        trigger: context.trigger,
        requestedPermissionProfile: requestedProfile,
        params: options?.params ?? {},
        ...(options?.maxRetries != null ? { maxRetries: options.maxRetries } : {}),
      },
    });

    // A `foreach` head adopts the approval flag of its first body node, and the
    // body node drops it: the user approves the PLAN once, before the loop
    // starts, rather than being asked again for every item.
    const firstBodyKey = new Map<string, string>();
    for (const n of graph.nodes) {
      if (n.parentKey && !firstBodyKey.has(n.parentKey)) firstBodyKey.set(n.parentKey, n.key);
    }
    const byKey = new Map(graph.nodes.map((n) => [n.key, n]));

    await pipelineRepository.createNodes(
      graph.nodes.map((n) => {
        if (n.kind === 'foreach') {
          const bodyHead = byKey.get(firstBodyKey.get(n.key) ?? '');
          return {
            pipelineId: pipeline.id,
            nodeKey: n.key,
            kind: 'foreach' as const,
            name: n.name,
            // A loop head runs no worker; the role is carried for display only.
            role: bodyHead ? built[bodyHead.templateIndex].role : 'general',
            toolIds: [],
            systemPrompt: '',
            input: '',
            requiresApproval: bodyHead ? built[bodyHead.templateIndex].requiresApproval : false,
            ordinal: n.ordinal,
          };
        }
        const b = built[n.templateIndex];
        return {
          pipelineId: pipeline.id,
          nodeKey: n.key,
          kind: n.kind === 'human' ? ('human' as const) : ('step' as const),
          name: b.name,
          role: b.role,
          toolIds: b.toolIds,
          systemPrompt: b.systemPrompt,
          input: '',
          // Asked on the loop head instead — see above.
          requiresApproval: n.parentKey ? false : b.requiresApproval,
          ordinal: n.ordinal,
          parentNodeKey: n.parentKey ?? null,
          maxTokens: b.maxTokens ?? null,
        };
      }),
    );

    await pipelineRepository.createEdges(
      graph.edges.map((e) => ({
        pipelineId: pipeline.id,
        fromNodeKey: e.from,
        toNodeKey: e.to,
        condition: e.condition,
        maxTraversals: e.maxTraversals ?? null,
        ordinal: e.ordinal,
      })),
    );

    const rootAgent = getAgentService();
    rootAgent['emit']({
      type: 'pipeline_event',
      userId,
      sessionId,
      data: {
        event: 'pipeline_created',
        pipelineId: pipeline.id,
        title,
        type,
        stageCount: graph.nodes.length,
      },
      timestamp: new Date(),
    });

    coreLogger.info(
      { pipelineId: pipeline.id, type, nodes: graph.nodes.length, edges: graph.edges.length },
      'Pipeline created',
    );

    if (linkedPlan && !linkedPlan.sourcePipelineId && graph.nodes.some(node => node.kind === 'foreach')
      && linkedPlan.steps.some(step => !['done', 'skipped'].includes(step.status))) {
      await pipelineRepository.addPlanItems(linkedPlan.steps.map((step, ordinal) => ({
        pipelineId: pipeline.id, ordinal, title: step.title, detail: step.evidence,
        status: step.status === 'done' || step.status === 'skipped' ? step.status : 'pending',
        result: step.status === 'done' ? step.evidence : null,
      })));
    }

    await pipelineRepository.saveCheckpoint({ pipelineId: pipeline.id, nodeKey: graph.entryKey,
      state: serializeWalk({ cursor: graph.entryKey, previousOutput: '', handoffChain: [], pipelineSources: [],
        traversals: {}, loopMarks: {}, pendingFeedback: {}, judgedContext: {}, currentItemId: null, steps: 0 }) });
    if (requestedProfile) {
      const controller = new AbortController();
      this.controllers.set(pipeline.id, controller);
      const parent = getAgentManager().get(rootAgentId)?.getStopSignal();
      this.signals.set(pipeline.id, parent ? AbortSignal.any([controller.signal, parent]) : controller.signal);
    }
    options?.onCreated?.(pipeline.id);
    if (requestedProfile && !hasPipelineAutonomy(context)) {
      const [entry] = await pipelineRepository.getNodes(pipeline.id);
      if (!entry) throw new Error('Pipeline has no entry stage for permission approval');
      const inherited = companionDelegation && JSON.stringify(companionDelegation.profile) === JSON.stringify(requestedProfile);
      const decision = inherited ? { approved: true, response: 'Approve' } : await this.requestPipelineApproval(pipeline, entry, rootAgent,
        `Approve this permission profile once for pipeline "${title}":\n${JSON.stringify(requestedProfile, null, 2)}`,
        `${permissionProfileDisclosure(requestedProfile)} allowCheckpointReplay permits repeating completed effects from a saved stage; uncertain outcomes still require inspection.`,
        context, ['Approve', 'Deny']) as { approved: boolean; response?: string };
      if (!decision.approved || replyAnswer(decision.response ?? '') !== 'approve') {
        const stopped = (await this.getPipeline(pipeline.id))?.status === 'stopped';
        this.controllers.delete(pipeline.id);
        this.signals.delete(pipeline.id);
        if (stopped) return { pipelineId: pipeline.id, result: 'Pipeline stopped before its permission profile was approved.' };
        await this.updatePipeline(pipeline.id, { status: 'paused', summary: 'Run permission profile was not approved; no stage has run.' });
        return { pipelineId: pipeline.id, result: 'Permission profile not approved.' };
      }
      pipeline.metadata = { ...pipeline.metadata, ...(inherited && companionDelegation ? { companionGoalId: companionDelegation.goalId } : {}), permissionProfile: { profile: requestedProfile, repoPath: requestedProfile.repoPath, approvedBy: userId, approvedAt: new Date().toISOString() } };
      await this.updatePipeline(pipeline.id, { status: 'running', metadata: pipeline.metadata });
      context = { ...context, attended: requestedProfile.overnight ? false : context.attended,
        metadata: { ...context.metadata, approvedRunGates: requestedProfile.autoApproveGates, overnightRun: requestedProfile.overnight } };
    }

    if (hasPipelineAutonomy(context)) {
      const environment = executionEnvironmentFor(context)!;
      recordRunEvent({ runId: sessionId, subject: 'pipeline', subjectId: pipeline.id, event: 'result',
        payload: { source: 'execution-environment', environmentId: environment.id, revision: environment.revision, approvedBy: userId } });
      context = { ...context, attended: false };
    }
    return this.runGraph({
      pipeline,
      graph,
      built,
      template,
      paramVars,
      description,
      title,
      context,
      rootAgentId,
      sessionId,
    });
  }

  /**
   * Tools the RUNTIME grants a node on top of its role's set.
   *
   * `plan` for any node that writes or revises the plan: the planner needs it
   * to emit the items, and every loop-body node needs it so a review or QA node
   * can append the work it just discovered. Granted rather than declared,
   * because a template author declares INTENT (`producesPlan`, `loopOverPlan`)
   * and having to also remember a tool id would make the declaration a trap
   * rather than a contract.
   */
  private grantedToolIds(b: { producesPlan?: boolean; loopOverPlan?: boolean }): string[] | undefined {
    return b.producesPlan || b.loopOverPlan ? ['plan'] : undefined;
  }

  /**
   * Walk the graph.
   *
   * One loop, one cursor. Every routing decision goes through `selectEdge`, so
   * the shape of a run is decided by the graph rather than by control flow
   * scattered through this method — which is what the old nested
   * stage-loop-plus-retry-while-loop was.
   */
  /** Every agent a pipeline walk spawns records the pipeline as its origin (Mission control). */
  private runGraph(args: Parameters<PipelineManager['runGraphInner']>[0]): ReturnType<PipelineManager['runGraphInner']> {
    return withAgentOrigin({ pipelineId: args.pipeline.id }, () => withSpan('pipeline.run', {
      'octipus.pipeline.id': args.pipeline.id,
      'octipus.session_id': args.sessionId,
    }, () => this.runGraphInner(args)));
  }

  /**
   * One node visit as a `pipeline.stage` span (src/core/tracing.ts): the
   * pipeline, the node key (`n0`, `loop1`: never the stage's name or prompt)
   * and the kind of node. The agent the stage runs nests under it.
   */
  private traceStage<T>(pipelineId: string, nodeKey: string, kind: string, stageType: string | undefined, run: () => Promise<T>): Promise<T> {
    return withSpan('pipeline.stage', {
      'octipus.pipeline.id': pipelineId,
      'octipus.pipeline.node_key': nodeKey,
      'octipus.pipeline.stage_kind': kind,
      'octipus.pipeline.stage_type': stageType,
    }, run);
  }

  private async runGraphInner(args: {
    pipeline: Pipeline;
    graph: PipelineGraph;
    built: ReturnType<typeof buildStagesFromTemplate>;
    template: { stages: StageTemplate[] };
    paramVars: Record<string, string>;
    description: string;
    title: string;
    context: AgentContext;
    rootAgentId: string;
    sessionId: string;
    /** Set when continuing an interrupted, paused, or rewound run. */
    resumeState?: WalkState;
    /** Set for one plan item's loop body running in its own lane (`runItemLanes`). */
    lane?: LaneScope;
  }): Promise<{ pipelineId: string; result: string }> {
    const { pipeline } = args;
    const previousDenialCount = Array.isArray(pipeline.metadata?.deniedRequests) ? pipeline.metadata.deniedRequests.length : 0;
    if (this.walking.has(pipeline.id)) {
      throw new Error(`Pipeline ${pipeline.id} is already being walked in this process.`);
    }
    this.walking.add(pipeline.id);
    const controller = this.controllers.get(pipeline.id) ?? new AbortController();
    this.controllers.set(pipeline.id, controller);
    // The root's stop signal, not its abort signal: create_pipeline returns a
    // handle while the run goes on, so the turn that started it ends long
    // before the pipeline does, and every run aborts its own signal on the way
    // out. Stopping the root agent still stops the pipeline.
    const parentSignal = args.resumeState ? undefined : getAgentManager().get(args.rootAgentId)?.getStopSignal();
    this.signals.set(pipeline.id, parentSignal ? AbortSignal.any([controller.signal, parentSignal]) : controller.signal);
    try {
      const result = await this.walk(args);
      const current = await this.getPipeline(pipeline.id);
      if (this.signals.get(pipeline.id)?.aborted && current?.status !== 'failed') {
        await this.updatePipeline(pipeline.id, { status: 'stopped', summary: 'Pipeline stopped; resume from the saved stage checkpoint.' });
        return { pipelineId: pipeline.id, result: 'Pipeline stopped; resume from the saved stage checkpoint.' };
      }
      if (current?.status === 'failed') {
        const items = await pipelineRepository.getPlanItems(pipeline.id);
        for (const item of items.filter(item => item.status === 'running')) {
          await pipelineRepository.updatePlanItem(item.id, { status: 'failed', result: current.summary ?? result.result });
        }
        const remaining = items.filter(item => !['done', 'skipped'].includes(item.status)).map(item => item.title);
        if (!result.result.includes('Remaining items:')) result.result += ` Remaining items: ${remaining.join('; ') || 'none'}.`;
        await this.updatePipeline(pipeline.id, { summary: result.result });
      }
      return result;
    } catch (error) {
      const current = await this.getPipeline(pipeline.id);
      if (this.signals.get(pipeline.id)?.aborted && current?.status !== 'failed') {
        await this.updatePipeline(pipeline.id, { status: 'stopped', summary: 'Pipeline stopped; resume from the saved stage checkpoint.' });
      } else if (!['paused', 'stopped', 'failed'].includes(current?.status ?? '')) {
        const items = await pipelineRepository.getPlanItems(pipeline.id);
        for (const item of items.filter(item => item.status === 'running')) {
          await pipelineRepository.updatePlanItem(item.id, { status: 'failed', result: error instanceof Error ? error.message : String(error) });
        }
        const remaining = items.filter(item => !['done', 'skipped'].includes(item.status)).map(item => item.title);
        await this.updatePipeline(pipeline.id, { status: 'failed', summary:
          `Pipeline execution failed: ${error instanceof Error ? error.message : String(error)}. Remaining items: ${remaining.join('; ') || 'none'}.` });
      }
      throw error;
    } finally {
      try {
        const current = await this.getPipeline(pipeline.id);
        const denialSummary = current ? pipelineNewDenialSummary(current, previousDenialCount) : undefined;
        if ((current?.metadata?.permissionProfile as { profile?: { overnight?: boolean } } | undefined)?.profile?.overnight && denialSummary) {
          const { body, newCount, totalCount } = denialSummary;
          await messageRepository.create({ sessionId: pipeline.sessionId, role: 'system', content: body,
            metadata: { pipelineId: pipeline.id, pipelineEvent: 'overnight_summary', newDenialCount: newCount, totalDenialCount: totalCount } });
          await getNotificationService().notify(pipeline.userId, 'pipeline_summary', 'Overnight pipeline summary', body, { pipelineId: pipeline.id });
        }
      } catch (error) { coreLogger.error({ error, pipelineId: pipeline.id }, 'Could not publish overnight denial summary'); }
      this.walking.delete(pipeline.id);
      this.controllers.delete(pipeline.id);
      this.signals.delete(pipeline.id);
    }
  }

  /** The walk itself. `runGraph` owns the one-walker-per-pipeline lease. */
  private async walk(args: Parameters<PipelineManager['runGraph']>[0]): Promise<{ pipelineId: string; result: string }> {
    const { pipeline, graph, built, template, paramVars, description, title, sessionId, lane } = args;
    // A lane's stages work in the item's worktree: CLI cwd and tool paths (`inheritedTreeMetadata`).
    const context: AgentContext = lane
      ? { ...args.context, metadata: { ...(args.context.metadata ?? {}), ...inheritedTreeMetadata(lane.worktree.path, lane.itemId), pipelineLane: lane.itemId } }
      : args.context;
    const rootAgent = getAgentService();
    const gates = pipelineGateCommands(
      graph.nodes.filter(n => n.templateIndex >= 0).map(n => ({ ...template.stages[n.templateIndex], nodeKey: n.key })),
      { description, ...paramVars },
    );
    const registry = getModelRegistry();
    const nodes = new Map((await pipelineRepository.getNodes(pipeline.id)).map((r) => [r.nodeKey, r]));
    const byKey = new Map(graph.nodes.map((n) => [n.key, n]));
    const workspaceRoot = lane ? lane.worktree.path : (runRepoPath(pipeline.metadata) ?? await this.resolveWorkspaceRoot(sessionId, context));
    // Evidence hooks judge work, so a run that declares no artifact stage has
    // nothing for them to judge, and an auditor stage is where a deliverable
    // is accepted (`runStageEvidence`).
    const graphProduces = graph.nodes.some((n) => n.templateIndex >= 0 && built[n.templateIndex].producesArtifacts === true);
    /**
     * Whether the work as it stands now has passing evidence. `passed` holds
     * only while no stage that may have changed files has run since the hooks
     * last passed. Completion needs `passed`; anything else runs the hooks
     * again at the end (`stale`), so no route to `completed` skips them.
     */
    let evidenceState: 'stale' | 'passed' = 'stale';
    let lastEvidence: EvidenceHookResult[] = [];
    let evidenceNote: string | undefined;
    /**
     * Each hook root as it resolved before any stage of this walk ran: a stage
     * that swaps a root for a symlink makes its hook refuse, never vanish.
     * Taken again on a resume, from the disk as it is then.
     */
    let evidencePins: Map<string, string | null> | undefined;
    if ((getConfig().agent.evidenceHooks?.length ?? 0) > 0) {
      try {
        evidencePins = pinEvidenceRoots(configuredEvidenceHooks());
      } catch (err) {
        // `runStageEvidence` reports the invalid setting where it would run.
        coreLogger.warn({ err: (err as Error).message, pipelineId: pipeline.id }, 'Could not read agent.evidenceHooks to pin hook roots');
      }
    }
    /** The last node the walk visited, for the end-of-run evidence check. */
    let lastNode: PipelineNodeRow | undefined;

    let previousOutput = '';
    // The last stage's reply with its ```handoff fence still in it. Kept beside
    // `previousOutput` (which is stripped, because the fence must never reach a
    // model or a user) purely so the handoff can be parsed from it — see the
    // `raw` note on `runStepNode`. Not checkpointed: a resumed run re-derives
    // its handoff from prose, which is the old behaviour and no worse.
    let previousRaw = '';
    /** Set when the walk left a node that had edges but could take none. */
    /** `repairs` is set when evidence failed at an auditor after its repair budget ran out. */
    let stoppedShort: { node: string; outcome: NodeOutcome | 'evidence_failed'; detail?: string; repairs?: number } | null = null;
    /**
     * A QA failure that burned its retries and could not be escalated.
     *
     * The walk forces `outcome = 'qa_pass'` there so it can keep going, and
     * that rewrite is what the exit below would otherwise see: it asks
     * `routeExhausted` about `qa_pass` edges, finds none exhausted, and reports
     * the run as having completed successfully — the exact scenario
     * `stoppedShort` was introduced to catch, reached through the one path that
     * launders the outcome on its way there. Remembered here so the exit can
     * answer with what actually happened.
     */
    let unescalatedQaFailure: { node: string; outcome: NodeOutcome } | null = null;
    /** Every settled QA verdict per auditor node, for the current plan item (`attempt-ledger.ts`). */
    const qaAttempts = new Map<string, QaAttempt[]>();
    /** Models the artifact-producing stages ran on, so a QA stage on one of them is flagged once. */
    const reviewModels: ReviewModelLedger = { builders: new Set<string>(), warned: false };
    const handoffChain: HandoffContext[] = [];
    // Source attribution: every successfully completed node (incl. retries)
    // appends one entry, rendered into the summary as `_Sources: ..._`.
    const pipelineSources: string[] = [];
    const traversals = new Map<string, number>();
    /** QA feedback waiting to be injected into the node it was sent back to. */
    const pendingFeedback = new Map<string, QAValidationResult>();
    /** The work a QA node judged, so an auditor-only re-run re-judges the same thing. */
    const judgedContext = new Map<string, string>();
    /** Rejection notice for a QA node re-running because its report was unaccountable. */
    let pendingRejection: string | undefined;
    const contractRetries = new Map<string, number>();
    /** Verdict repairs spent in the current audit round, per item and auditor (`VERDICT_REPAIR_LIMIT`). */
    const verdictRepairs = new Map<string, number>();
    /** Evidence-hook repairs spent per item and auditor (`EVIDENCE_REPAIR_LIMIT`). Never reset within an item. */
    const evidenceRepairs = new Map<string, number>();
    let contractFeedback: string | undefined;
    /** That node's rejected report, handed back to it so the retry is a correction. */
    let rejectedReport: string | undefined;
    /** The plan item currently in flight, when inside a `foreach` body. */
    let currentItem: PlanItemRow | null = null;
    /** Handoff-chain length when each loop was first entered — the per-item reset point. */
    const loopMarks = new Map<string, number>();

    let cursor: string | null = graph.entryKey;
    /** The checkpoint's attempt and its progress, taken over by the first node a resume enters. */
    let resumedAttempt: string | undefined;
    let resumedPartial: StagePartial | undefined;
    // Backstop. Every cycle is individually bounded, but a template that
    // compiles to something pathological must fail loudly rather than bill for
    // an afternoon.
    let steps = 0;
    const MAX_STEPS = 500;

    const restoreWalk = async (r: WalkState, deferred = false) => {
      cursor = r.cursor;
      previousOutput = r.previousOutput;
      handoffChain.splice(0, handoffChain.length, ...r.handoffChain);
      pipelineSources.splice(0, pipelineSources.length, ...new Set([...r.pipelineSources, ...pipelineSources]));
      if (!deferred) traversals.clear();
      const bodyHead = byKey.get(r.cursor)?.parentKey;
      const bodyKeys = new Set(graph.nodes.filter(node => node.parentKey === bodyHead).map(node => node.key));
      // A prerequisite's body counters must not consume the deferred item's retry budget.
      if (deferred) for (const edge of graph.edges) if (bodyKeys.has(edge.from)) traversals.delete(edgeId(edge));
      for (const [k, v] of Object.entries(r.traversals)) {
        if (!deferred || graph.edges.some(edge => edgeId(edge) === k && bodyKeys.has(edge.from))) traversals.set(k, v);
      }
      pendingFeedback.clear(); judgedContext.clear(); contractRetries.clear(); qaAttempts.clear(); verdictRepairs.clear();
      for (const [k, v] of Object.entries(r.verdictRepairs ?? {})) verdictRepairs.set(k, v);
      evidenceRepairs.clear();
      for (const [k, v] of Object.entries(r.evidenceRepairs ?? {})) evidenceRepairs.set(k, v);
      for (const [key, attempts] of Object.entries(r.qaAttempts ?? {})) if (Array.isArray(attempts)) qaAttempts.set(key, attempts);
      for (const [k, v] of Object.entries(r.loopMarks)) loopMarks.set(k, v);
      for (const [k, v] of Object.entries(r.pendingFeedback)) pendingFeedback.set(k, v);
      for (const [k, v] of Object.entries(r.judgedContext)) judgedContext.set(k, v);
      pendingRejection = r.pendingRejection;
      contractFeedback = r.contractFeedback;
      for (const [k, v] of Object.entries(r.contractRetries ?? {})) contractRetries.set(k, v);
      rejectedReport = r.rejectedReport;
      steps = Math.max(steps, r.steps);
      currentItem = r.currentItemId
        ? (await pipelineRepository.getPlanItems(pipeline.id)).find((i) => i.id === r.currentItemId) ?? null
        : null;
      resumedAttempt = r.attemptId;
      resumedPartial = r.partial;
      return currentItem;
    };

    // Resuming or rewinding: adopt the snapshot taken when the target node was
    // last entered. Everything the walker carries is restored except the plan
    // item, which is re-read from the row (the user may have edited it while
    // the run sat paused).
    if (args.resumeState) {
      const r = args.resumeState;
      currentItem = await restoreWalk(r);
      const loopHead = byKey.get(cursor)?.parentKey;
      if (currentItem?.status === 'skipped' && loopHead) {
        // The item this checkpoint was inside was skipped while the run was
        // stopped (`resume_pipeline` skipItems): go on from the loop head,
        // which takes the next pending item and leaves the skip as recorded.
        cursor = loopHead;
        currentItem = null;
        resumedAttempt = resumedPartial = undefined;
      } else if (currentItem && ['failed', 'pending'].includes(currentItem.status)) {
        await pipelineRepository.updatePlanItem(currentItem.id, { status: 'running' });
        currentItem.status = 'running';
      }
      if (r.finalEvidence) {
        // Paused at the end-of-run evidence check: run only that check again.
        lastNode = nodes.get(r.finalEvidence.nodeKey);
        if (!lastNode) throw new Error(`Checkpoint names an unknown node "${r.finalEvidence.nodeKey}" for the end-of-run evidence check.`);
        cursor = null;
      }
    }

    while (cursor) {
      let persisted = await this.getPipeline(pipeline.id);
      if (persisted && ['paused', 'stopped'].includes(persisted.status)) return { pipelineId: pipeline.id, result: persisted.summary ?? 'Pipeline paused.' };
      if (lane) {
        // A lane re-reads its item before every stage: a user skip ends it here.
        const own = (await pipelineRepository.getPlanItems(pipeline.id)).find(item => item.id === lane.itemId);
        if (!own || own.status === 'skipped') return { pipelineId: pipeline.id, result: 'Plan item skipped.' };
        // Back at the loop head: the body passed QA. The lane loop merges it.
        if (byKey.get(cursor)?.kind === 'foreach') {
          lane.passed = { output: previousOutput };
          return { pipelineId: pipeline.id, result: previousOutput };
        }
      }
      if (persisted?.metadata?.pendingItemEdits) {
        await pipelineRepository.applyItemEdits(pipeline.id);
        persisted = await this.getPipeline(pipeline.id);
        if (currentItem) {
          currentItem = (await pipelineRepository.getPlanItems(pipeline.id)).find(item => item.id === currentItem!.id) ?? null;
          const head: string | undefined = byKey.get(cursor)?.parentKey;
          if (currentItem?.status === 'skipped' && head) {
            cursor = head; currentItem = null; resumedAttempt = resumedPartial = undefined;
          }
        }
      }
      // Node boundary: snapshot first, then honour a pause request. Snapshot
      // BEFORE the node runs, so resuming re-enters this node rather than
      // trying to continue a worker turn mid-flight.
      const isResumedAttempt = !!resumedAttempt;
      const attemptId = resumedAttempt ?? randomUUID();
      const partial = resumedPartial?.attemptId === attemptId && resumedPartial.itemId === (currentItem?.id ?? null) ? resumedPartial : undefined;
      resumedAttempt = resumedPartial = undefined;
      const snapshot: WalkState = {
        qaAttempts: Object.fromEntries(qaAttempts),
        contractRetries: Object.fromEntries(contractRetries),
        verdictRepairs: Object.fromEntries(verdictRepairs),
        evidenceRepairs: Object.fromEntries(evidenceRepairs),
        contractFeedback,
        cursor,
        previousOutput,
        handoffChain,
        pipelineSources,
        traversals: Object.fromEntries(traversals),
        loopMarks: Object.fromEntries(loopMarks),
        pendingFeedback: Object.fromEntries(pendingFeedback),
        judgedContext: Object.fromEntries(judgedContext),
        pendingRejection,
        rejectedReport,
        currentItemId: currentItem?.id ?? null,
        steps,
        attemptId,
        ...(partial ? { partial } : {}),
      };
      // Ordinal prerequisites are the serial loop's; lanes order by `dependsOn`.
      if (currentItem && !lane) {
        const ordered = await pipelineRepository.getPlanItems(pipeline.id);
        const active = ordered.find(item => item.id === currentItem!.id);
        const prerequisite = active && ordered.find(item => item.status === 'pending' && item.ordinal < active.ordinal);
        const head: string | undefined = byKey.get(cursor)?.parentKey ?? (byKey.get(cursor)?.kind === 'foreach' ? cursor : undefined);
        const auditor = head ? graph.nodes.filter(node => node.parentKey === head).find(node => built[node.templateIndex].stageType === 'qa_validation') : undefined;
        const resumeCursor = byKey.get(cursor)?.parentKey ? cursor : auditor?.key;
        if (prerequisite && head && resumeCursor) {
          const saved = { ...snapshot, cursor: resumeCursor,
            previousOutput: byKey.get(cursor)?.kind === 'foreach' ? judgedContext.get(resumeCursor) ?? previousOutput : previousOutput };
          const latest = await this.getPipeline(pipeline.id);
          const deferred = (latest?.metadata?.deferredItems ?? {}) as Record<string, unknown>;
          await this.updatePipeline(pipeline.id, { metadata: { ...latest?.metadata, deferredItems: { ...deferred, [currentItem.id]: deferred[currentItem.id] ?? serializeWalk(saved) } } });
          await pipelineRepository.updatePlanItem(currentItem.id, { status: 'pending' });
          cursor = head; currentItem = null; resumedAttempt = resumedPartial = undefined;
          continue;
        }
      }
      // A lane's checkpoint is its own (`plan_items.lane.walk`): the run's
      // checkpoint stays at the loop head, so a run resume re-enters the lanes.
      if (lane) await lane.progress({ stage: byKey.get(cursor)?.name ?? cursor, walk: serializeWalk(snapshot) });
      const checkpoint = lane ? null : await pipelineRepository.saveCheckpoint({
        pipelineId: pipeline.id,
        nodeKey: cursor,
        state: serializeWalk(snapshot),
      }, context.metadata?.replayApprovalReceipt as PipelineReplayReceipt | undefined);
      if (context.metadata?.replayApprovalReceipt) delete context.metadata.replayApprovalReceipt;

      if (await this.pauseRequested(pipeline.id)) {
        await this.updatePipeline(pipeline.id, {
          status: 'paused',
          summary: `Paused at "${byKey.get(cursor)?.name ?? cursor}". Resume to continue from here.`,
        });
        return {
          pipelineId: pipeline.id,
          result: `Pipeline paused before "${byKey.get(cursor)?.name ?? cursor}".`,
        };
      }

      // Pipeline token pool. Per-node caps bound a VISIT; this bounds the RUN,
      // which is the only bound a `foreach` respects — its item count is not
      // known when the run starts, because a review or QA node can append
      // items to the plan while the loop is running. Checked at the node
      // boundary, so an over-budget run stops before paying for one more node
      // rather than mid-turn.
      const pool = typeof persisted?.metadata?.tokenBudget === 'number' ? persisted.metadata.tokenBudget : getConfig().agent.pipelineTokenBudget;
      const spent = [...nodes.values()].reduce((sum, n) => sum + n.tokensUsed, 0);
      let companionExhausted=false;
      const {getDb}=await import('@/db/postgres'); const {companionGoals,companionSessionLinks}=await import('@/db/schema/companion-supervision');
      const {and,eq,inArray,or,isNull}=await import('drizzle-orm');
      const [supervised]=await getDb().select({id:companionGoals.id}).from(companionGoals).innerJoin(companionSessionLinks,eq(companionSessionLinks.goalId,companionGoals.id)).where(and(eq(companionSessionLinks.sessionId,sessionId),or(isNull(companionSessionLinks.pipelineId),eq(companionSessionLinks.pipelineId,pipeline.id)),eq(companionSessionLinks.active,true),eq(companionSessionLinks.ownership,'owner'),eq(companionGoals.userId,pipeline.userId),eq(companionGoals.workspaceId,pipeline.workspaceId!),inArray(companionGoals.state,['active','queued','waiting'])));
      if(supervised && pipeline.workspaceId)companionExhausted=await (await import('@/core/companion/scheduling')).companionRemainingBudget({userId:pipeline.userId,workspaceId:pipeline.workspaceId},supervised.id)<1000;
      const summary = companionExhausted?'Explicit supervised goal token budget exhausted. Checkpoint preserved; update the goal budget to continue.':poolExhaustedSummary(pool, spent, byKey.get(cursor)?.name ?? cursor);
      // Finish only the active item's body and its loop-head bookkeeping.
      // A loop elsewhere in the graph must not exempt pre/post-loop work.
      const budgetNode = byKey.get(cursor);
      const finishingItem = currentItem && (budgetNode?.parentKey || budgetNode?.kind === 'foreach');
      if (summary && (companionExhausted || !finishingItem)) {
        // The budget gate pauses the whole run, also from a lane (R5).
        await this.updatePipeline(pipeline.id, { status: 'paused', summary }, { runWide: true });
        recordRunEvent({
          runId: sessionId,
          subject: 'pipeline',
          subjectId: pipeline.id,
          event: 'budget_exhausted',
          payload: { pool, spent, nodeKey: cursor },
        });
        return { pipelineId: pipeline.id, result: summary };
      }

      if (pool > 0 && spent >= pool * .8 && !persisted?.metadata?.budgetWarning) {
        const items = await pipelineRepository.getPlanItems(pipeline.id);
        const budget = pipelineBudget(persisted ?? pipeline, [...nodes.values()], items, pool);
        await this.updatePipeline(pipeline.id, { metadata: { ...persisted?.metadata, budgetWarning: budget } });
        void getNotificationService().notify(pipeline.userId, 'pipeline_budget', 'Pipeline token pool is at least 80% spent',
          `${Math.round(budget.percent ?? 0)}% spent. Projected remaining: ${budget.projectedRemainingTokens ?? 'not enough evidence'} tokens. The current item will finish verification. A budget acknowledgement is required only if projected remaining work exceeds the pool.`, { pipelineId: pipeline.id })
          .catch(error => coreLogger.error({ error }, 'Could not notify pipeline budget warning'));
      }

      if (++steps > MAX_STEPS) {
        await this.updatePipeline(pipeline.id, {
          status: 'failed',
          summary: `Pipeline exceeded ${MAX_STEPS} node visits — the graph is not converging.`,
        });
        return {
          pipelineId: pipeline.id,
          result: `Pipeline stopped: exceeded ${MAX_STEPS} node visits without finishing.`,
        };
      }

      const gnode = byKey.get(cursor);
      const node = nodes.get(cursor);
      if (node) lastNode = node;
      if (!gnode || !node) {
        await this.updatePipeline(pipeline.id, { status: 'failed', summary: `Unknown node '${cursor}'.` });
        return { pipelineId: pipeline.id, result: `Pipeline failed: unknown node '${cursor}'.` };
      }

      await this.updatePipeline(pipeline.id, { currentNodeKey: cursor, status: 'running', summary: `Running "${node.name}"${currentItem ? ` for "${currentItem.title}"` : ''}.` });
      // Atomic: parallel lanes walk the same node rows; a read-modify-write here loses visits.
      await this.db.update(pipelineNodes).set({ visits: sql`${pipelineNodes.visits} + 1` }).where(eq(pipelineNodes.id, node.id));
      node.visits += 1;

      // The run log records the WALK, which the node rows cannot: a row's
      // `status` is overwritten on every revisit, so a retry or a loop pass
      // leaves no trace there. Ordering, timing and checkpoint boundaries all
      // read from here.
      recordRunEvent({
        runId: sessionId,
        subject: 'pipeline_node',
        subjectId: node.nodeKey,
        event: 'node_entered',
        payload: { pipelineId: pipeline.id, name: node.name, role: node.role, kind: gnode.kind, visit: node.visits,
          itemId: currentItem?.id ?? null, itemTitle: currentItem?.title ?? null, attemptId, attempt: node.visits },
      });

      let outcome: NodeOutcome;

      // Per-step sign-off, unchanged from the linear runtime: a step declaring
      // `requiresApproval` pauses before it runs. Gated on `previousOutput`
      // because there is nothing to approve before the first stage produced
      // anything. The `foreach` head asks its own, different question (the
      // whole plan, once) in `runForeachNode`.
      if (gnode.kind === 'step' && node.requiresApproval && previousOutput) {
        const decision = await this.approveStepNode({
          pipeline, node, handoffChain, previousOutput, context, title, gates,
          autoApprove: approvesUnattended(context, built[gnode.templateIndex]),
          independentAutoApprove: built[gnode.templateIndex]?.autoApproveUnattended === true && context.attended === false,
        });
        if (decision === 'stop') {
          return { pipelineId: pipeline.id, result: `Pipeline stopped at "${node.name}".` };
        }
        if (decision === 'skip') {
          await this.updateNode(node.id, { status: 'skipped' });
          // A skipped QA node must still take its `qa_pass` edge — it has no
          // unconditional one, and "no edge" would end the walk silently.
          outcome = built[gnode.templateIndex].stageType === 'qa_validation' ? 'qa_pass' : 'ok';
          const skipEdge = selectEdge(graph, cursor, outcome, traversals);
          if (!skipEdge) {
            // Same question at the second exit. A skipped QA node whose only
            // routes are `qa_fail`/`audit_gate_failed` leaves the walk here,
            // and leaving `stoppedShort` null reported it green.
            // Ask about the outcome `selectEdge` was just given, not a
            // hardcoded 'ok': MATCHES.ok is ['always'] while MATCHES.qa_pass is
            // ['qa_pass','always'], so a skipped qa_validation node was having
            // its exhaustion checked against the wrong edge set.
            stoppedShort = routeExhausted(graph, cursor, outcome, traversals)
              ? { node: node.name, outcome }
              : null;
            break;
          }
          traversals.set(edgeId(skipEdge), (traversals.get(edgeId(skipEdge)) ?? 0) + 1);
          cursor = skipEdge.to;
          continue;
        }
      }

      if (gnode.kind === 'human') {
        // A QA node can route its rejection here (a human node is a legal retry
        // target). Consume it like a step does, or the person is re-asked the
        // original question with no idea what was rejected.
        const humanFeedback = pendingFeedback.get(cursor);
        if (humanFeedback) pendingFeedback.delete(cursor);
        const asked = await this.traceStage(pipeline.id, cursor, 'human', undefined, () => this.runHumanNode({
          pipeline,
          node,
          stageTemplate: template.stages[gnode.templateIndex],
          description,
          paramVars,
          previousOutput,
          feedback: humanFeedback,
          context,
          title,
        }));
        if (asked.stopped) return asked.stopped;
        previousOutput = asked.output;
        previousRaw = asked.raw;
        pipelineSources.push(`stage(${node.ordinal + 1}: ${node.name}/human)`);
        outcome = 'ok';
      } else if (gnode.kind === 'foreach') {
        // A loop's cap is declared on its first body step that sets one
        // (`describePlanLoops` reads the template the same way).
        const body = graph.nodes.filter((n) => n.parentKey === cursor).sort((a, b) => a.ordinal - b.ordinal);
        const maxItems = body
          .map((n) => built[n.templateIndex]?.maxPlanItems)
          .find((v): v is number => typeof v === 'number') ?? null;
        // R8: with maxParallelItems 1 (the default) the serial loop below is unchanged.
        // ponytail: a loop capped by maxPlanItems stays serial; lanes have no per-run item cap yet.
        // Saved lane state outlives a lowered limit: those items go on as lanes (at the new
        // limit, even 1), never through the serial claim, which would ignore their worktrees.
        const laneStateLeft = (await pipelineRepository.getPlanItems(pipeline.id)).some(item => item.lane && item.lane.state !== 'done');
        const inLanes = laneStateLeft || (maxItems === null && ((await this.getPipeline(pipeline.id))?.maxParallelItems ?? 1) > 1);
        const stepResult = await this.traceStage(pipeline.id, cursor, 'foreach', undefined, () => this.runForeachNode({
          claim: !inLanes,
          pipeline,
          node,
          currentItem,
          lastOutput: previousOutput,
          context,
          title,
          gates,
          maxItems,
          // The plan's sign-off is the first body step's (see the head's `requiresApproval`).
          autoApprove: approvesUnattended(context, body[0] ? built[body[0].templateIndex] : undefined),
          independentAutoApprove: !!body[0] && built[body[0].templateIndex]?.autoApproveUnattended === true && context.attended === false,
        }));
        if (stepResult.stopped) return stepResult.stopped;
        currentItem = stepResult.item;
        outcome = stepResult.outcome;

        if (inLanes && outcome === 'loop_next') {
          const loopEntry = loopMarks.has(cursor) ? loopMarks.get(cursor) as number : handoffChain.length;
          const lanes = await this.runItemLanes({ walkArgs: args, context, head: cursor, previousOutput,
            handoffChain: handoffChain.slice(0, loopEntry), gates, workspaceRoot });
          if (lanes.stopped) return lanes.stopped;
          await this.updateNode(node.id, { status: 'completed', completedAt: new Date() });
          outcome = 'loop_done';
          currentItem = null;
          // The lanes changed the merged tree: the end-of-run hooks judge it.
          evidenceState = 'stale';
        }

        if (outcome === 'loop_next' && currentItem) {
          const latest = await this.getPipeline(pipeline.id);
          const deferred = (latest?.metadata?.deferredItems ?? {}) as Record<string, unknown>;
          const saved = hydrateWalk(deferred[currentItem.id]);
          if (saved) {
            const prerequisiteOutput = previousOutput;
            const { [currentItem.id]: _restored, ...remaining } = deferred;
            currentItem = await restoreWalk(saved, true);
            previousOutput += `\n\nCompleted prerequisite evidence: ${prerequisiteOutput.slice(-8000)}`;
            // Persist the restored checkpoint before consuming its recovery record.
            await pipelineRepository.saveCheckpoint({ pipelineId: pipeline.id, nodeKey: saved.cursor,
              state: serializeWalk({ ...saved, previousOutput, steps, traversals: Object.fromEntries(traversals), pipelineSources: [...pipelineSources] }) });
            await this.updatePipeline(pipeline.id, { metadata: { ...latest?.metadata, deferredItems: remaining } });
            continue;
          }
        }

        if (outcome === 'loop_next') {
          // Each item starts from the state the loop was entered in. Two things
          // are per-item, not per-run: the retry budget on the body's QA edges
          // (item 1 burning three retries must not leave item 7 with zero), and
          // the handoff chain (every entry is concatenated into every later
          // prompt, so an unreset chain grows by one body pass per item until
          // it swamps the context).
          if (!loopMarks.has(cursor)) loopMarks.set(cursor, handoffChain.length);
          handoffChain.length = loopMarks.get(cursor) as number;
          const bodyKeys = new Set(
            graph.nodes.filter((n) => n.parentKey === cursor).map((n) => n.key),
          );
          for (const e of graph.edges) if (bodyKeys.has(e.from)) traversals.delete(edgeId(e));
          for (const key of bodyKeys) qaAttempts.delete(key);
        }
      } else {
        const stage = built[gnode.templateIndex];
        const b = { ...stage, hostServices: stageHostServices(stage, persisted ?? pipeline) };
        const stageTemplate = template.stages[gnode.templateIndex];
        const isQa = b.stageType === 'qa_validation';
        // Only a stage inside the plan loop is judging one item.
        const coordinatorCriteria = currentItem && gnode.parentKey ? (currentItem.acceptance ?? []).filter(coordinatorCriterion) : [];
        let coordinatorEvidence = '';
        if (coordinatorCriteria.length) {
          const visible = await workPlanRepository.read(pipeline.sessionId, pipeline.userId);
          const unmet = coordinatorCriteria.find(criterion => !coordinatorCriterionSatisfied(criterion, visible.current?.steps ?? []));
          if (unmet) return this.pauseForCoordinator(pipeline, node, `Coordinator-owned criterion is unmet: ${unmet}`, attemptId, currentItem?.id ?? null);
          coordinatorEvidence = `Coordinator verified these visible-plan checks at revision ${visible.revision}: ${coordinatorCriteria.join("; ")}. Do not invoke coordinator-only plan tools; verify the product acceptance below.`;
        }
        const itemAcceptance = currentItem && gnode.parentKey ? (currentItem.acceptance ?? []).filter(criterion => !coordinatorCriterion(criterion)) : [];

        // An auditor-only re-run must re-read the work it judged, not its own
        // previous verdict — otherwise a real retry followed by a rubber stamp
        // re-judges superseded work.
        if (isQa && pendingRejection) previousOutput = judgedContext.get(cursor) ?? previousOutput;

        const handoffText = handoffChain.length > 0 ? formatHandoffChain(handoffChain) : '';
        let input = expandPromptTemplate(stageTemplate.promptTemplate, {
          description,
          previousOutput: handoffText || previousOutput,
          ...paramVars,
        });

        // R1: only a run the user made parallel asks the planner for footprints;
        // the serial run's prompts stay as they were (R8).
        if (b.producesPlan && (persisted?.maxParallelItems ?? 1) > 1) {
          input += '\n\nThis run works on independent plan items in parallel. For every item you add with plan__add_items, ' +
            'give `dependsOn` (the items that must be finished and merged first, by id or by the title of an item in the same batch) ' +
            'and `touches` (repository-relative paths or globs it changes, plus named shared resources such as `db-schema` or ' +
            '`CHANGELOG`). Be precise: an item without `touches` never runs beside another, and a wrong declaration shows up as a merge conflict.';
        }
        if (b.producesPlan) {
          const existing = await pipelineRepository.getPlanItems(pipeline.id);
          if (existing.length) {
            input += `\n\nThe pipeline already contains the linked work plan. Call plan__list_items and refine it with plan__update_item. Preserve completed items and all remaining scope; do not append duplicates. Append only newly discovered work.\n${existing.map(item => `- ${item.id}: [${item.status}] ${item.title}`).join('\n')}`;
            const details = pipeline.metadata?.sourcePlanDetails;
            if (typeof details === 'string' && details) input += `\n\nOriginal plan details:\n${details}`;
          }
        }

        // The item this pass is for. Appended rather than only substituted, so
        // a template written before plan loops existed still sees it.
        if (currentItem && gnode.parentKey) {
          input += `\n\n---\nCURRENT PLAN ITEM (#${currentItem.ordinal + 1}): ${currentItem.title}` +
            (currentItem.detail ? `\n${currentItem.detail}` : '') +
            (itemAcceptance.length
              ? `\n\nAcceptance criteria (QA will check each one):\n${itemAcceptance.map((c) => `- ${c}`).join('\n')}`
              : '') +
            `\n\nWork ONLY on this item. Anything else you discover: add it to the plan with ` +
            `\`plan__add_items\` instead of doing it here.`;
        }

        const feedback = pendingFeedback.get(cursor);
        if (feedback) {
          pendingFeedback.delete(cursor);
          input = `Previous attempt had issues:\n${feedback.feedback}\n\nPlease fix these issues:\n` +
            `${feedback.issues.join('\n')}\n\nOriginal task:\n${input}`;
        }

        // Non-terminal nodes emit a structured ```handoff block for whoever
        // runs next; `createHandoffContext` prefers it over regex scraping.
        if (coordinatorEvidence) input = `${coordinatorEvidence}\n\n${input}`;
        if (graph.edges.some((e) => e.from === cursor)) input += HANDOFF_EMIT_INSTRUCTION;
        // A rejected REPORT is corrected, not re-audited (`qaVerdictCorrectionInput`).
        // Without the report to hand — a resume from a checkpoint written before
        // this existed — fall back to the full re-audit.
        const correcting = isQa && !!pendingRejection && !!rejectedReport;
        const reportUnderCorrection = correcting ? (rejectedReport as string) : undefined;
        // Nothing below runs, and nothing is read, on an install with no hooks.
        // Not in a lane: hooks judge the project's root, not the lane's worktree.
        // The end-of-run check runs them on the merged tree.
        const hooksDeclared = isQa && !lane && (getConfig().agent.evidenceHooks?.length ?? 0) > 0;
        // A project-wide command judges the whole deliverable, so inside a plan
        // loop it runs on the LAST item only: `npm test` against item 1 of 10
        // legitimately fails for the nine nobody has written yet, and would
        // bounce every early item back to the implementer.
        // In a lane, never: its worktree lacks the siblings merged meanwhile. The
        // command runs as the post-merge gate on the merged run branch instead.
        let lastItem = !lane;
        // Asked on a verdict-repair visit too: the hooks run there when the
        // evidence is stale, and must not judge item 1 of N against a
        // project-wide check either.
        if (!lane && isQa && currentItem && gnode.parentKey && ((!correcting && stageTemplate.verifyCommand) || hooksDeclared)) {
          lastItem = isFinalPlanItem(await pipelineRepository.getPlanItems(pipeline.id), currentItem);
        }

        // Evidence hooks, before anything is asked of the auditor. Not on an
        // auditor-only re-run (`pendingRejection`): nothing changed since the
        // hooks last ran against this work.
        const evidenceKey = `${currentItem?.id ?? 'run'}:${cursor}`;
        if (isQa && evidenceState === 'stale' && hooksDeclared && graphProduces && lastItem) {
          const evidence = await this.runStageEvidence({ pipeline, node, sessionId, context, role: b.role, hostServices: b.hostServices,
            checkScope: `${gnode.parentKey && currentItem ? `item:${currentItem.id}` : 'run'}:node:${node.nodeKey}`,
            repair: evidenceRepairs.get(evidenceKey) ?? 0, pins: evidencePins });
          if (evidence.stopped) return evidence.stopped;
          if (evidence.blocked) return this.pauseForEnvironment(pipeline, node, evidence.blocked, attemptId, currentItem?.id ?? null);
          // Nothing ran: the evidence stays stale and the end-of-run check
          // decides again.
          if (evidence.unmatched) evidenceNote = evidence.unmatched;
          if (evidence.failed) {
            // The deliverable is not accepted, whatever an auditor would say
            // about it: the auditor is not asked. The failure goes back to
            // the stage the auditor would send failing work to, on its own
            // budget, and an exhausted budget ends the run failed.
            const used = evidenceRepairs.get(evidenceKey) ?? 0;
            const retryEdge = graph.edges.find((e) => e.from === cursor && e.condition === 'qa_fail');
            const detail = evidenceSummary(evidence.results);
            await this.updateNode(node.id, { status: 'failed', error: `Evidence hooks failed:\n${detail}`.slice(0, 8000) });
            if (!retryEdge || used >= EVIDENCE_REPAIR_LIMIT) {
              coreLogger.warn({ pipelineId: pipeline.id, stage: node.name, repairs: used, limit: EVIDENCE_REPAIR_LIMIT },
                'Evidence hooks still fail and no repair is left — stopping the pipeline');
              stoppedShort = { node: node.name, outcome: 'evidence_failed', detail, repairs: used };
              break;
            }
            evidenceRepairs.set(evidenceKey, used + 1);
            // Whatever this auditor was in the middle of (a verdict repair, a
            // re-audit) is moot: the work is going back to be changed.
            pendingRejection = undefined;
            rejectedReport = undefined;
            verdictRepairs.delete(evidenceKey);
            pendingFeedback.set(retryEdge.to, evidenceRepairFeedback(evidence.results, used + 1));
            recordRunEvent({ runId: sessionId, subject: 'pipeline_node', subjectId: node.nodeKey, parentSubjectId: retryEdge.to, event: 'node_failed',
              payload: { pipelineId: pipeline.id, itemId: currentItem?.id ?? null, attemptId, reason: 'evidence_failed', evidenceRepair: used + 1, limit: EVIDENCE_REPAIR_LIMIT } });
            coreLogger.warn({ pipelineId: pipeline.id, stage: node.name, repair: used + 1, limit: EVIDENCE_REPAIR_LIMIT, to: retryEdge.to },
              'Evidence hooks failed — sending the work back for repair');
            cursor = retryEdge.to;
            continue;
          }
          if (evidence.results.length) {
            evidenceState = 'passed';
            lastEvidence = evidence.results;
          }
        }
        // Passing hooks for the work as it stands are the ground truth, on a
        // re-audit or contract retry of the same work too, where they are
        // not run again.
        if (isQa && evidenceState === 'passed' && !correcting) input = `${evidenceGroundTruth(lastEvidence)}\n\n---\n\n${input}`;

        // Run the command that DEFINES success, once, before the auditor turn.
        //
        // `runsCommands` only ever declared THAT a stage runs something, never
        // what — so a verify stage got a numbered checklist ("run the
        // regression test, run the full suite, try the original repro, check
        // for edge cases") and spent its iterations rediscovering the command.
        // Handing it a real exit code instead turns research back into
        // judgement, which is what an auditor is actually for.
        //
        // The result is stated whether it passed or failed: a failing verify
        // command is exactly the evidence the auditor needs to write an honest
        // FAIL, and hiding it would leave it guessing again.
        // The hooks executed what this auditor would have executed, and it was
        // told not to re-run them: holding it to `runsCommands` would fail it
        // for obeying, exactly as with a `verifyCommand` below.
        let frameworkVerified = isQa && evidenceState === 'passed';
        if (isQa && !correcting && stageTemplate.verifyCommand) {
          const command = expandPromptTemplate(stageTemplate.verifyCommand, {
            description,
            previousOutput: handoffText || previousOutput,
            ...paramVars,
          }).trim();
          // An UNRESOLVED reference is not a command. A template whose steps
          // were copied without its parameters — the former CLI seed script
          // clones the shipped steps, and a user template built the same way —
          // leaves `{{param.verifyCommand}}` standing, and running that literal
          // hands the auditor `RESULT: FAILED` for a command that never
          // existed, labelled as the ground truth it must not re-check. The
          // only safe reading of a placeholder is "no command was supplied".
          const unresolved = command.includes('{{');
          if (unresolved) {
            coreLogger.warn(
              { pipelineId: pipeline.id, stage: node.name, command },
              'Stage verifyCommand still holds an unresolved template reference — not running it',
            );
          }
          // One project-wide command, run once, on the LAST plan item (above).
          if (command && !unresolved && lastItem) {
            const evidence = await runStageVerifyCommand(command, {
              userId: context.userId,
              sessionId,
              workspaceId: context.workspaceId,
              space: context.space,
              role: b.role,
              toolIds: b.toolIds,
              hostServices: b.hostServices,
            });
            const environment = evidence.startsWith('ENVIRONMENT BLOCKED:') || evidence.includes('\nENVIRONMENT BLOCKED:') ? evidence : undefined;
            if (environment) return this.pauseForEnvironment(pipeline, node, environment, attemptId, currentItem?.id ?? null);
            input = `${evidence}\n\n---\n\n${input}`;
            frameworkVerified = true;
          }
        }

        if (isQa) {
          input = correcting
            ? qaVerdictCorrectionInput(
                reportUnderCorrection as string,
                pendingRejection as string,
                graph.edges.some((e) => e.from === cursor),
                itemAcceptance,
              )
            : withQaVerdictContract(input, pendingRejection, itemAcceptance);
          judgedContext.set(cursor, handoffText || previousOutput);
        }

        const retryKey = `${currentItem?.id ?? "run"}:${cursor}`;
        // A correction resumed from a checkpoint an older version wrote carries
        // no repair count; it is this round's first repair, and is counted as one.
        if (correcting && !verdictRepairs.get(retryKey)) verdictRepairs.set(retryKey, 1);
        const retryCount = contractRetries.get(retryKey) ?? 0;
        const retryLimit = stageTemplate.maxRetries ?? 3;
        if (contractFeedback) input += `\n\nPrevious attempt failed its stage contract: ${contractFeedback}\nCorrect this failure and provide evidence of the required work. If a real pending user decision blocks work, report blockedOnDecision with its plan item id and question. Do not fabricate edits, weaken assertions, or repeat a noisy benchmark to satisfy a file count.`;
        const decisions = persisted?.metadata?.userDecisions;
        const itemDecisions = Array.isArray(decisions) ? decisions.filter((decision: unknown): decision is Record<string, unknown> => {
          if (!decision || typeof decision !== 'object') return false;
          const recorded = decision as Record<string, unknown>;
          return (recorded.blockedItemId === currentItem?.id || recorded.itemId === currentItem?.id) && typeof recorded.question === 'string'
            && typeof recorded.response === 'string' && recorded.response.trim().length > 0;
        }) : [];
        if (itemDecisions.length) input += `\n\nRECORDED USER DECISIONS: ${JSON.stringify(itemDecisions)}\nFollow these recorded answers for this item's required work; do not re-ask settled questions or invent a different rule.`;
        const verificationOnly = b.producesArtifacts && itemDecisions.some(recorded => recorded.blockedItemId === currentItem?.id && recorded.nodeKey === node.nodeKey && recorded.attemptId === attemptId);
        const declaredWork = verificationOnly ? { ...b, producesArtifacts: false, runsCommands: true } : b;
        let stageObserved = false;
        const stepResult = await this.traceStage(pipeline.id, cursor, 'step', b.stageType ?? 'standard', () => this.runStepNode({
          ...(evidencePins ? { onObserved: (seen: boolean) => { stageObserved = seen; } } : {}),
          retryContract: retryCount < retryLimit,
          pipeline,
          node,
          // A correction visit is told to run and change nothing, so it is not
          // judged against declarations it was just forbidden to satisfy.
          // Same reasoning for a framework-verified visit: it was handed the
          // exit code and told not to re-run it, so `runsCommands` would fail
          // the stage for obeying — and the command it declares it must execute
          // has been executed, by the framework, for this visit.
          declared: correcting
            ? correctionDeclaration(declaredWork)
            : frameworkVerified
              ? { ...declaredWork, runsCommands: false }
              : declaredWork,
          stageTemplate,
          input,
          // A correction visit is told to re-read nothing, and its own prompt
          // already carries the full report it must fix. Appending the judged
          // work as "context from previous steps" on top of that made the
          // correction prompt LARGER than the re-audit it replaces, and invited
          // a weak model to do the one thing it was forbidden to do.
          stageContext: correcting ? '' : handoffText || previousOutput,
          graph,
          context,
          registry,
          workspaceRoot,
          rootAgentId: args.rootAgentId,
          title,
          reviewModels,
          attemptId,
          itemTitle: currentItem?.title ?? null,
          startReason: contractFeedback ? `contract_retry: ${contractFeedback}` : correcting ? `verdict_repair ${verdictRepairs.get(retryKey) ?? 0}/${VERDICT_REPAIR_LIMIT}: ${pendingRejection}` : feedback ? `qa_rework: ${feedback.feedback}` : isResumedAttempt ? 'resume' : graph.edges.some(edge => edge.condition === 'qa_fail' && (traversals.get(edgeId(edge)) ?? 0) > 0) ? 'qa_rework' : 'item_stage',
          itemId: currentItem?.id ?? null,
          ...(checkpoint ? { checkpoint: { seq: checkpoint.seq, state: checkpoint.state as Record<string, unknown> } } : {}),
          partial,
        }));
        // A stage that may have changed files makes earlier evidence stale. A
        // read-only one cannot, but only while its snapshot could see the
        // workspace; where it could not, it is treated as having written.
        evidenceState = evidenceAfterStage(evidenceState, b.readOnly === true, stageObserved as boolean);
        if (stepResult.contractFailure) {
          contractRetries.set(retryKey, retryCount + 1);
          contractFeedback = stepResult.contractFailure;
          continue;
        }
        contractFeedback = undefined;
        if (stepResult.stopped) return stepResult.stopped;

        // The corrected reply is the verdict block alone, and the audit it
        // belongs to is the report it was written against, so the two are
        // re-joined. What the GATE reads stays the corrected reply alone:
        // re-parsing the pair would find the old, rejected block first
        // (`parseQAResult` takes the first fence that parses) and re-reject the
        // correction it never looked at.
        //
        // The pair is for the RECORD, not for the next node — a QA node with an
        // outgoing edge always emits a handoff, so downstream reads
        // `handoffText` and never this. It is the node row, the UI and the audit
        // trail that would otherwise keep a bare verdict with the findings gone.
        const verdictText = stripHandoffBlock(stepResult.raw);
        // A correction reply is the verdict block alone. If it carries no
        // handoff fence there is nothing structured to parse, and scraping the
        // bare verdict would build the downstream handoff out of JSON with every
        // finding gone — which is what re-joining the report exists to prevent.
        // Fall back to the re-joined pair in that case, not to the bare reply.
        previousRaw = parseStructuredHandoff(stepResult.raw) ? stepResult.raw : '';
        previousOutput = reportUnderCorrection
          ? stripPipelineControlBlocks(`${reportUnderCorrection}\n\n${stepResult.output}`)
          : stepResult.output;
        // `runStepNode` stored the reply it received, which for a correction is
        // the verdict block ALONE — so the node row, the UI and the audit trail
        // lost the findings the verdict belongs to. Re-persist the pair the next
        // node reads, so what was audited survives where it can be inspected.
        if (reportUnderCorrection) {
          await this.updateNode(node.id, { output: previousOutput });
        }
        pipelineSources.push(`stage(${node.ordinal + 1}: ${node.name}/${node.role})`);
        pendingRejection = undefined;
        rejectedReport = undefined;

        if (isQa) {
          const auditScope = auditScopeBefore(
            node.ordinal,
            graph.nodes.map((n) => n.name),
            graph.nodes.map((n) => (n.templateIndex >= 0 ? built[n.templateIndex].producesArtifacts : false)),
            handoffConfidenceByStage(handoffChain),
          );
          const qaResult = await this.gateQaVerdict(verdictText, auditScope, {
            sessionId,
            pipelineId: pipeline.id,
            stageName: node.name,
            checkScope: `${gnode.parentKey && currentItem ? `item:${currentItem.id}` : 'run'}:node:${node.nodeKey}`,
            ...(correcting ? { repairAttempt: verdictRepairs.get(retryKey) ?? 0 } : {}),
          }, itemAcceptance);
          // A rejected REPORT says nothing about the work, so only a verdict
          // the gate let stand is an attempt worth remembering.
          if (qaResult && !qaResult.auditGateFailed) {
            const ledger = qaAttempts.get(cursor) ?? [];
            ledger.push(attemptFromVerdict(qaResult, itemAcceptance, ledger.length + 1, await workspaceHead(workspaceRoot, context)));
            qaAttempts.set(cursor, ledger);
          }
          if (qaResult && isVerdictRepair(qaResult)) {
            // The audit happened; only its verdict block is missing or
            // incomplete. Re-ask the same auditor for the block alone, given
            // its own report (`qaVerdictCorrectionInput`), WITHOUT taking an
            // edge: neither the implementer's `qa_fail` budget nor the
            // auditor's `audit_gate_failed` re-audit budget pays for a
            // formatting miss. Its own bound keeps it from looping.
            const used = verdictRepairs.get(retryKey) ?? 0;
            if (used < VERDICT_REPAIR_LIMIT) {
              verdictRepairs.set(retryKey, used + 1);
              pendingRejection = qaResult.feedback;
              // The original report, not the growing pile — re-embedding each
              // round's verdict block would enlarge the prompt every repair.
              rejectedReport = reportUnderCorrection ?? verdictText;
              coreLogger.warn(
                { pipelineId: pipeline.id, stage: node.name, reason: qaResult.auditGateReason, repair: used + 1, limit: VERDICT_REPAIR_LIMIT },
                'QA verdict needs repair — re-asking the auditor for the verdict block only',
              );
              continue;
            }
            // Repairs used up: the same typed stop an exhausted audit route
            // has always been. Never a pass, and never a verdict read out of
            // prose the gate already refused.
            coreLogger.warn(
              { pipelineId: pipeline.id, stage: node.name, reason: qaResult.auditGateReason, limit: VERDICT_REPAIR_LIMIT },
              'QA verdict still unusable after every repair — stopping the pipeline',
            );
            verdictRepairs.delete(retryKey);
            stoppedShort = { node: node.name, outcome: 'audit_gate_failed' };
            break;
          }
          // A verdict the gate could read settles this audit round's repairs.
          verdictRepairs.delete(retryKey);
          if (!qaResult || qaResult.passed) {
            outcome = 'qa_pass';
          } else if (qaResult.auditGateFailed) {
            // A COVERAGE rejection: the auditor never examined stages it
            // passed. The repair prompt forbids re-reading anything, so it
            // could only re-word, the gate would reject the same uncovered
            // stages, and the budget would burn down with the missing stage
            // still unexamined. This one re-audits for real, on the edge.
            outcome = 'audit_gate_failed';
            pendingRejection = qaResult.feedback;
            rejectedReport = undefined;
          } else {
            outcome = 'qa_fail';
          }
          if (qaResult && outcome !== 'qa_pass') {
            // Carry the verdict to whichever node the edge sends the work to —
            // the implementer on a retry, this same auditor on a re-report.
            const nextEdge = selectEdge(graph, cursor, outcome, traversals);
            if (nextEdge) {
              pendingFeedback.set(nextEdge.to, qaResult);
            } else if (outcome === 'qa_fail' && isRetryExhausted(graph, cursor, traversals)) {
              // Retries used up and QA still says no: ask a human rather than
              // looping, and rather than quietly accepting a failing verdict.
              const retryEdge = graph.edges.find((e) => e.from === cursor && e.condition === 'qa_fail');
              const escalated = await this.escalateQaFailure({
                pipeline,
                node,
                qaResult,
                attempts: retryEdge ? (traversals.get(edgeId(retryEdge)) ?? 0) : 0,
                bestAttemptNote: describeBestAttempt(qaAttempts.get(cursor) ?? []),
                context,
              });
              if (escalated) return escalated;
              unescalatedQaFailure = { node: node.name, outcome: 'qa_fail' as NodeOutcome };
              outcome = 'qa_pass';
            }
          }
        } else {
          outcome = 'ok';
        }
      }

      const edge = selectEdge(graph, cursor, outcome, traversals);
      if (!edge) {
        // Two very different exits share this one `break`, and they used to
        // share a summary too. A node with no route for this outcome has
        // finished; a node whose route existed and is now exhausted stopped
        // short of where it was going, and reporting "completed successfully"
        // for that is the same false green the evidence gate exists to prevent,
        // one level up — a QA stage can fail, burn its retry budget, and hand
        // the failing work back as a success. See `routeExhausted` for why "has
        // any outgoing edge" is the wrong test.
        stoppedShort =
          unescalatedQaFailure ??
          (routeExhausted(graph, cursor, outcome, traversals) ? { node: node.name, outcome } : null);
        break;
      }

      traversals.set(edgeId(edge), (traversals.get(edgeId(edge)) ?? 0) + 1);
      await pipelineRepository.recordTraversal(pipeline.id, edge.from, edge.to, edge.condition);
      recordRunEvent({
        runId: sessionId,
        subject: 'pipeline_node',
        subjectId: edge.from,
        parentSubjectId: edge.to,
        event: 'edge_traversed',
        payload: {
          pipelineId: pipeline.id,
          itemId: currentItem?.id ?? null,
          attemptId,
          condition: edge.condition,
          outcome,
          traversals: traversals.get(edgeId(edge)),
        },
      });

      // A handoff is only built when moving FORWARD. A retry re-does work the
      // chain already describes; appending there would grow the chain without
      // bound and tell the next reader the same story twice.
      // `foreach` is the only kind with nothing to hand off — it runs no work.
      // A human node MUST hand off: the next node builds its prompt from the
      // chain when one exists, so an answer left out of it is silently dropped.
      if (gnode.kind !== 'foreach' && (edge.condition === 'always' || edge.condition === 'qa_pass')) {
        const target = nodes.get(edge.to);
        if (target) {
          handoffChain.push(
            await createHandoffContext({
              from: { role: node.role, stageName: node.name, stageIndex: node.ordinal },
              to: { role: target.role, stageName: target.name, stageIndex: target.ordinal },
              originalRequest: description,
              // RAW, so the structured block is still there to parse. Passing
              // the stripped reply made `parseStructuredHandoff` return null on
              // every stage, silently downgrading every handoff to regex-scraped
              // prose while the prompt kept demanding a fence.
              stageOutput: previousRaw || previousOutput,
            }),
          );
        }
      }

      cursor = edge.to;
    }

    // A lane ends here when its body stopped short: that is its own block, never the run's end.
    if (lane) {
      if (stoppedShort) lane.block ??= `Stopped at "${stoppedShort.node}" (${stoppedShort.outcome})${stoppedShort.detail ? `: ${stoppedShort.detail}` : ''}`;
      return { pipelineId: pipeline.id, result: lane.block ?? 'The lane ended without passing its loop body.' };
    }

    // The backstop. Every route to `completed` passes here: a skipped auditor,
    // a skipped final plan item, a run with no auditor at all, or a stage that
    // changed files after the auditor last ran the hooks. If hooks apply and
    // the work as it stands has no passing result, they run now, and a
    // failure blocks completion. There is no stage left to repair through.
    if (!stoppedShort && graphProduces && evidenceState === 'stale' && lastNode) {
      const producer = [...graph.nodes].reverse().find((n) => n.templateIndex >= 0 && built[n.templateIndex].producesArtifacts === true);
      const stage = producer ? built[producer.templateIndex] : undefined;
      const persisted = await this.getPipeline(pipeline.id);
      const evidence = await this.runStageEvidence({ pipeline, node: lastNode, sessionId, context, role: stage?.role ?? lastNode.role,
        hostServices: stage ? stageHostServices(stage, persisted ?? pipeline) : false, checkScope: 'run:final', repair: 0,
        pins: evidencePins });
      if (evidence.stopped) return evidence.stopped;
      if (evidence.blocked) {
        // Checkpoint a position AFTER the walk, so a resume runs this check
        // again and replays no stage.
        await pipelineRepository.saveCheckpoint({ pipelineId: pipeline.id, nodeKey: lastNode.nodeKey,
          state: serializeWalk({ cursor: lastNode.nodeKey, previousOutput, handoffChain, pipelineSources, traversals: Object.fromEntries(traversals),
            loopMarks: Object.fromEntries(loopMarks), pendingFeedback: {}, judgedContext: {}, currentItemId: null, steps,
            evidenceRepairs: Object.fromEntries(evidenceRepairs),
            finalEvidence: { nodeKey: lastNode.nodeKey } }) });
        return this.pauseForEnvironment(pipeline, lastNode, `End-of-run evidence check: ${evidence.blocked}`, randomUUID(), null);
      }
      if (evidence.unmatched) evidenceNote = evidence.unmatched;
      if (evidence.failed) stoppedShort = { node: lastNode.name, outcome: 'evidence_failed', detail: evidenceSummary(evidence.results) };
    } else if (!stoppedShort && !graphProduces && (getConfig().agent.evidenceHooks?.length ?? 0) > 0) {
      evidenceNote = 'Evidence hooks are configured, but this run declares no artifact-producing stage, so none ran.';
    }

    const baseSummary = stoppedShort?.outcome === 'evidence_failed'
      ? `Pipeline "${title}" FAILED at "${stoppedShort.node}": ` +
        (stoppedShort.repairs === undefined
          ? 'the project\'s evidence hooks failed when the run was about to complete, with no stage left to repair the work, '
          : `the project's evidence hooks still fail after ${stoppedShort.repairs} repair attempt(s) (limit ${EVIDENCE_REPAIR_LIMIT}), `) +
        `so the deliverable was not accepted.\n\n${stoppedShort.detail ?? ''}\n\nLast output:\n\n${previousOutput}`
      : stoppedShort
      ? `Pipeline "${title}" STOPPED at "${stoppedShort.node}" (${stoppedShort.outcome}) — ` +
        `no route out of that stage was left to take, so the remaining stages never ran. ` +
        `Last output:\n\n${previousOutput}`
      : `Pipeline "${title}" completed successfully. Final output:\n\n${previousOutput}`;
    const summary = appendSources(evidenceNote && !stoppedShort ? `${baseSummary}\n\n_${evidenceNote}_` : baseSummary, pipelineSources);
    await this.updatePipeline(pipeline.id, {
      status: stoppedShort ? 'failed' : 'completed',
      summary,
      // `completedAt` marks a run that FINISHED. Stamping it on one that stopped
      // short would keep every duration and success rate computed from its
      // presence counting this as a completion, whatever `status` says.
      ...(stoppedShort ? {} : { completedAt: new Date() }),
    });

    rootAgent['emit']({
      type: 'pipeline_event',
      userId: pipeline.userId,
      sessionId,
      // The UI and the notification below say the same thing the row does — a
      // run that stopped short must not arrive as a completion anywhere.
      data: {
        event: stoppedShort ? 'pipeline_failed' : 'pipeline_completed',
        pipelineId: pipeline.id,
        title,
        ...(stoppedShort ? { stoppedAt: stoppedShort.node, outcome: stoppedShort.outcome } : {}),
      },
      timestamp: new Date(),
    });

    getNotificationService().notify(
      pipeline.userId,
      // The TYPE, not only the title — anything filtering on `pipeline_complete`
      // would otherwise keep counting a stopped run as a finished one.
      stoppedShort ? 'pipeline_failed' : 'pipeline_complete',
      stoppedShort ? `Pipeline "${title}" stopped at "${stoppedShort.node}"` : `Pipeline "${title}" completed`,
      (previousOutput || '').slice(0, 200),
      { pipelineId: pipeline.id },
    ).catch((err: unknown) => coreLogger.error({ err }, 'background task failed in pipeline-manager'));

    return { pipelineId: pipeline.id, result: summary };
  }

  /**
   * List pipeline templates for a user.
   */
  async listTemplates(userId: string) {
    return this.db
      .select()
      .from(pipelineTemplates)
      .where(eq(pipelineTemplates.userId, userId))
      .orderBy(desc(pipelineTemplates.createdAt));
  }

  /**
   * Get pipeline by ID with stages.
   */
  async getPipeline(id: string): Promise<Pipeline | null> {
    return pipelineRepository.findById(id);
  }

  /**
   * Get a pipeline's nodes, in display order. Execution order lives in the
   * edges — see `getGraph`.
   */
  async getNodes(pipelineId: string): Promise<PipelineNodeRow[]> {
    return pipelineRepository.getNodes(pipelineId);
  }

  /** Nodes, edges, and the live plan — everything the UI needs to draw a run. */
  async getGraph(pipelineId: string) {
    const [nodes, edges, plan] = await Promise.all([
      pipelineRepository.getNodes(pipelineId),
      pipelineRepository.getEdges(pipelineId),
      pipelineRepository.getPlanItems(pipelineId),
    ]);
    return { nodes, edges, plan };
  }

  /**
   * List pipelines for a user.
   */
  async listByUser(userId: string): Promise<Pipeline[]> {
    return this.db
      .select()
      .from(pipelines)
      .where(eq(pipelines.userId, userId))
      .orderBy(desc(pipelines.createdAt));
  }

  /**
   * List all pipelines (admin).
   */
  async listAll(): Promise<Pipeline[]> {
    return this.db
      .select()
      .from(pipelines)
      .orderBy(desc(pipelines.createdAt));
  }

  /**
   * Stop a running pipeline.
   */
  /**
   * Ask a running pipeline to stop at its next node boundary.
   *
   * Cooperative rather than a kill: the walker checks this flag where it also
   * writes its checkpoint, so a pause always lands on a state that can be
   * resumed. A node already in flight finishes — killing a worker mid-turn
   * loses its work and buys nothing back.
   */
  async pause(pipelineId: string): Promise<boolean> {
    const pipeline = await this.getPipeline(pipelineId);
    if (!pipeline || pipeline.status !== 'running') return false;
    await this.updatePipeline(pipelineId, {
      metadata: { ...(pipeline.metadata ?? {}), pauseRequested: true },
    });
    return true;
  }

  /**
   * Boot sweep: a pipeline left `running` by a dead process is paused, so its
   * newest checkpoint becomes resumable. Returns how many were reconciled.
   *
   * Deliberately not an auto-resume: restarting paid work without being asked
   * is the wrong default, and the run may have been killed on purpose.
   */
  async reconcileInterrupted(): Promise<number> {
    const rows = await this.db
      .update(pipelines)
      .set({
        status: 'paused',
        summary: 'Interrupted by a restart — resume to continue from the last checkpoint.',
        metadata: sql`COALESCE(${pipelines.metadata}, '{}'::jsonb) || jsonb_build_object('interruption', jsonb_build_object('reason', 'server_restart', 'actor', 'server', 'at', now()))`,
        updatedAt: new Date(),
      })
      // `awaiting_approval` is just as dead after a restart: the walker that was
      // blocked on the question is gone, and nothing will ever answer it.
      .where(inArray(pipelines.status, ['running', 'awaiting_approval']))
      .returning({ id: pipelines.id });

    // The stage the dead process was inside is still marked `running`, and its
    // worker died with that process. Leaving the row is a claim that work is in
    // flight when none is — the same class of lie as a run that reports success
    // after stopping short, one level down. `pending` is the honest state: the
    // interrupted node RE-RUNS on resume (a worker turn cannot be picked up
    // halfway), and `resume` locates itself from the checkpoints and
    // `currentNodeKey`, never from a node's status, so nothing reads the value
    // being reset here.
    //
    // `awaiting_approval` for the same reason the pipeline sweep above treats
    // it as dead: the walker sitting inside `requestApproval` is gone and
    // nothing will ever answer the question, so a stage row still claiming to
    // be waiting on the user is the identical lie one status over. `stop()`
    // already resets both together.
    if (rows.length > 0) {
      await this.db
        .update(pipelineNodes)
        .set({ status: 'pending' })
        .where(
          and(
            inArray(
              pipelineNodes.pipelineId,
              rows.map((r) => r.id),
            ),
            inArray(pipelineNodes.status, ['running', 'awaiting_approval']),
          ),
        );
    }
    return rows.length;
  }

  /** True once, then cleared — a pause request is consumed by the walker. */
  private async pauseRequested(pipelineId: string, runWide = laneScope.getStore()?.pipelineId === pipelineId): Promise<boolean> {
    const pipeline = await this.getPipeline(pipelineId);
    const meta = (pipeline?.metadata ?? {}) as Record<string, unknown>;
    if (!meta.pauseRequested) return false;
    const { pauseRequested: _drop, ...rest } = meta;
    // A user pause is the run's, not one lane's: the lane that sees it first
    // pauses the run, and every lane stops at its next stage boundary.
    if (runWide) {
      await pipelineRepository.updatePipeline(pipelineId, { status: 'paused', summary: 'Paused on request; lanes keep their saved stage. Resume to continue them.', metadata: rest },
        { keepStored: [...RUN_KEPT, 'pendingApproval'] });
      return true;
    }
    await this.updatePipeline(pipelineId, { metadata: rest });
    return true;
  }

  /**
   * Continue a pipeline that is not running — after a pause, a crash, or a
   * rewind.
   *
   * `fromSeq` selects which checkpoint to walk from; without it the newest one
   * wins, which is "carry on". Rewinding is the same call with an older seq:
   * the checkpoints after it are dropped (they describe a future that is being
   * replaced) and the walk re-enters that node with the state it had then.
   *
   * The node that was interrupted RE-RUNS, as the same attempt unless
   * `freshAttempt`: a resumable CLI continues that attempt's conversation, and
   * any other worker is handed its saved progress, marked INCOMPLETE.
   */
  private resuming = new Map<string, AbortController>();
  private resumeWatchdogs = new Map<string, ReturnType<typeof setInterval>>();

  private clearResumeWatchdog(id: string) {
    clearInterval(this.resumeWatchdogs.get(id));
    this.resumeWatchdogs.delete(id);
  }

  /** Human review can wait; scheduling after review must make progress within two minutes. */
  private watchResume(id: string) {
    this.clearResumeWatchdog(id);
    let since = Date.now();
    let checking = false;
    const timer = setInterval(() => {
      if (checking) return;
      checking = true;
      void (async () => {
        const row = await this.getPipeline(id);
        if (this.resumeWatchdogs.get(id) !== timer) return;
        if (!row || ['completed', 'failed'].includes(row.status)) { this.clearResumeWatchdog(id); return; }
        if (row.status === 'awaiting_approval') { since = Date.now(); return; }
        if (Date.now() - since < 120_000) return;
        this.clearResumeWatchdog(id);
        const error = new Error('Resume watchdog: no stage started within 2 minutes of scheduling. Saved checkpoints are available for recovery.');
        await this.updatePipeline(id, { status: 'failed', summary: error.message });
        this.resuming.get(id)?.abort(error);
        this.controllers.get(id)?.abort(error);
      })().catch(error => coreLogger.error({ error, pipelineId: id }, 'Resume watchdog failed'))
        .finally(() => { checking = false; });
    }, 5000);
    timer.unref();
    this.resumeWatchdogs.set(id, timer);
  }

  async resume(pipelineId: string, opts: { fromSeq?: number; onResumed?: () => void; onAccepted?: () => void; freshAttempt?: boolean } = {}): Promise<{ pipelineId: string; result: string }> {
    if (this.resuming.has(pipelineId)) throw new Error(`Pipeline ${pipelineId} is already awaiting resume or running.`);
    this.resuming.set(pipelineId, new AbortController());
    try { return await this.resumeReviewed(pipelineId, opts); }
    catch (error) {
      const current = await this.getPipeline(pipelineId);
      if (current && !['running', 'paused', 'stopped', 'completed', 'failed'].includes(current.status)) {
        await this.updatePipeline(pipelineId, { status: 'failed', summary: `Resume failed: ${String(error)}` });
      }
      throw error;
    }
    finally { this.resuming.delete(pipelineId); this.clearResumeWatchdog(pipelineId); }
  }

  private async resumeReviewed(
    pipelineId: string,
    opts: { fromSeq?: number; onResumed?: () => void; onAccepted?: () => void; freshAttempt?: boolean },
  ): Promise<{ pipelineId: string; result: string }> {
    const pipeline = await this.getPipeline(pipelineId);
    if (!pipeline) throw new Error(`Pipeline ${pipelineId} not found.`);
    if (typeof pipeline.metadata?.resumeAfter === 'string' && Date.parse(pipeline.metadata.resumeAfter) > Date.now()) throw new Error(`Pipeline deferred until ${pipeline.metadata.resumeAfter}. Edit the item's scope with evidence to waive this constraint before resuming.`);
    // Two walkers on one pipeline would write the same node rows and pay for
    // the same workers twice. `awaiting_approval` counts as live: a walker is
    // sitting inside `requestApproval` with the run in hand. After a restart
    // that promise is gone, and the boot sweep is what turns those rows into
    // `paused` so this guard stops applying.
    if (pipeline.status === 'running' || pipeline.status === 'awaiting_approval') {
      throw new Error(`Pipeline ${pipelineId} is already ${pipeline.status}.`);
    }
    if (this.walking.has(pipelineId)) {
      throw new Error(`Pipeline ${pipelineId} is already being walked in this process.`);
    }

    const checkpoint = opts.fromSeq != null
      ? await pipelineRepository.getCheckpoint(pipelineId, opts.fromSeq)
      : (await pipelineRepository.getCheckpoints(pipelineId, 1))[0] ?? null;
    if (!checkpoint) {
      throw new Error(`Pipeline ${pipelineId} has no checkpoint to resume from.`);
    }
    const resumeState = hydrateWalk(checkpoint.state);
    if (!resumeState) {
      throw new Error(`Checkpoint ${checkpoint.seq} does not hold a readable walk state.`);
    }

    // The context is rebuilt from the pipeline row rather than passed in: the
    // caller of a resume is an HTTP request or a boot-time sweep, neither of
    // which holds the agent context the original run was started with, and
    // everything downstream needs from it is on the row.
    const originSession = await sessionRepository.findById(pipeline.sessionId);
    // The scope is re-resolved, membership included (D5): a pipeline resumes
    // with the trigger of the session that started it, recorded at creation.
    const startedBy = (pipeline.metadata as { trigger?: AgentTrigger } | null)?.trigger ?? 'user';
    const scope = await resolveAgentScope({ session: originSession, userId: pipeline.userId, trigger: startedBy });
    // Its stages write, so the starter must still hold a write role: one
    // downgraded since the pipeline started does not resume it (as `createAndRun`).
    if (scope.space && !can(scope.space.role, 'run_agent_write')) {
      throw new SpaceError('forbidden_role', `Your role (${scope.space.role}) cannot resume a pipeline in this space`);
    }
    const replayScope: PipelineReplayScope = { pipelineId, checkpointSeq: checkpoint.seq,
      headSeq: (await pipelineRepository.getCheckpoints(pipelineId, 1))[0]?.seq ?? checkpoint.seq,
      stateHash: createHash('sha256').update(JSON.stringify(checkpoint.state)).digest('hex'),
      nodeKey: checkpoint.nodeKey, attemptId: resumeState.attemptId ?? null, freshAttempt: opts.freshAttempt === true };
    const context = buildAgentContext({
      attended: (pipeline.metadata?.permissionProfile as { profile?: { overnight?: boolean } } | undefined)?.profile?.overnight ? false : channelCanPrompt(originSession?.channelType),
      id: pipeline.rootAgentId,
      sessionId: pipeline.sessionId,
      userId: pipeline.userId,
      scope,
      topic: 'general',
      role: ROOT_ROLE,
      root: true,
      model: '',
      status: 'running',
      metadata: { ...((originSession?.context as { executionEnvironmentId?: string } | null)?.executionEnvironmentId ? { executionEnvironmentId: (originSession!.context as { executionEnvironmentId: string }).executionEnvironmentId } : {}), ...((originSession?.context as { projectPath?: string } | null)?.projectPath ? { projectPath: (originSession!.context as { projectPath: string }).projectPath } : {}), pipelineId, resumed: true, replayScope, approvedContinuationAttemptId: !opts.freshAttempt && checkpoint.seq === (await pipelineRepository.getCheckpoints(pipelineId, 1))[0]?.seq ? resumeState.attemptId : undefined, overnightRun: (pipeline.metadata?.permissionProfile as { profile?: { overnight?: boolean } } | undefined)?.profile?.overnight === true, approvedRunReplay: (pipeline.metadata?.permissionProfile as { profile?: { allowCheckpointReplay?: boolean } } | undefined)?.profile?.allowCheckpointReplay === true, approvedRunGates: (pipeline.metadata?.permissionProfile as { profile?: { autoApproveGates?: boolean } } | undefined)?.profile?.autoApproveGates === true },
    });
    return withAgentUsage(pipeline.userId, scope, () => this.resumeWalk(pipeline, pipelineId, opts, checkpoint, resumeState, context));
  }

  private async resumeWalk(
    pipeline: Pipeline,
    pipelineId: string,
    opts: { fromSeq?: number; onResumed?: () => void; onAccepted?: () => void; freshAttempt?: boolean },
    checkpoint: NonNullable<Awaited<ReturnType<typeof pipelineRepository.getCheckpoint>>>,
    resumeState: NonNullable<ReturnType<typeof hydrateWalk>>,
    context: AgentContext,
  ): Promise<{ pipelineId: string; result: string }> {

    const priorNodes = await pipelineRepository.getNodes(pipelineId);
    // Return the handle before a human replay review can wait indefinitely.
    await this.updatePipeline(pipelineId, { status: 'planning', summary: 'Scheduling resume from the saved checkpoint.' });
    this.watchResume(pipelineId);
    opts.onAccepted?.();
    const resumeSignal = this.resuming.get(pipelineId)?.signal;
    await withExecutionSignal(context, resumeSignal,
      // A resume of the end-of-run evidence check re-enters no stage, so stage
      // visits alone are no reason to review a replay; recorded tool actions still are.
      () => actionRecovery.reviewPipeline(context, pipelineId, !resumeState.finalEvidence && priorNodes.some(node => node.visits > 0), async (summary, recoveryActionIds) => {
        const permissions = getPermissionManager();
        const reviewId = await permissions.requestApproval(context.userId, `pipeline:${pipelineId}`, 'action_recovery', 'replay_pipeline',
          { warning: summary, pipelineId, recoveryActionIds, replayScope: context.metadata?.replayScope }, context.sessionId, 'Review pipeline replay', resumeSignal, context.workspaceId);
        const pendingApproval: PendingStageApproval = { requestId: reviewId, workerRequestId: null, stage: 'Resume review',
          nodeKey: resumeState.cursor, attemptId: resumeState.attemptId ?? '', itemId: resumeState.currentItemId, item: null,
          toolId: 'action_recovery', action: 'replay_pipeline', toolName: 'resume_pipeline', subject: summary, reason: 'Review possible repeated effects before resuming', fingerprint: null, hostServices: false };
        await this.updatePipeline(pipelineId, { status: 'awaiting_approval', summary: 'Waiting for resume review.',
          metadata: { ...((await this.getPipeline(pipelineId))?.metadata ?? {}), pendingApproval } });
        const approved = await permissions.waitForApproval(reviewId, { agentId: `pipeline:${pipelineId}`, signal: resumeSignal });
        const current = await this.getPipeline(pipelineId);
        const { pendingApproval: _answered, ...metadata } = current?.metadata ?? {};
        await this.updatePipeline(pipelineId, { metadata, ...(approved ? {} : { status: current?.status === 'stopped' ? 'stopped' as const : pipeline.status, summary: pipeline.status === 'completed' ? pipeline.summary : 'Resume review was not approved; no stage was restarted.' }) });
        return { approved, reviewId };
      }));

    // Rebuild what the run was compiled from. The template is read by type and
    // recompiled rather than stored: a graph is a pure function of the template,
    // and the node/edge rows the walker reads are already persisted.
    const template = await getPipelineTemplate(pipeline.type, pipeline.userId ?? undefined);
    // The creation-time override only ever lived in memory; without re-applying
    // it here every QA edge silently reverts to the default of 3.
    const resumeMaxRetries = ((pipeline.metadata ?? {}) as { maxRetries?: number }).maxRetries;
    if (resumeMaxRetries != null) {
      for (const stage of template.stages) {
        stage.maxRetries = resumeMaxRetries;
      }
    }
    const built = buildStagesFromTemplate(template, pipeline.description ?? '');
    const graph = compileTemplateToGraph(template.stages);
    const graphErrors = [...validateGraph(graph), ...stageContractErrors(template.stages)];
    if (graphErrors.length > 0) {
      throw new Error(`Pipeline "${pipeline.type}" no longer compiles: ${graphErrors.join('; ')}`);
    }
    // The persisted nodes are the run; the template is only how they were
    // produced. If a recipe was edited while this run sat paused, the recompiled
    // keys no longer line up — an inserted stage points the walk at a node row
    // that does not exist, and a reorder runs one stage's prompt through
    // another's role. Refuse rather than half-run a graph nobody designed.
    const persistedKeys = new Set((await pipelineRepository.getNodes(pipelineId)).map((n) => n.nodeKey));
    const missing = graph.nodes.filter((n) => !persistedKeys.has(n.key)).map((n) => n.key);
    if (missing.length > 0 || persistedKeys.size !== graph.nodes.length) {
      throw new Error(
        `Recipe "${pipeline.type}" has changed since this run started ` +
          `(${missing.length > 0 ? `new nodes ${missing.join(', ')}` : 'node count differs'}). ` +
          `Start a new run instead of resuming this one.`,
      );
    }

    const storedParams = ((pipeline.metadata ?? {}) as { params?: Record<string, unknown> }).params ?? {};
    const paramVars = paramTemplateVars(resolveRecipeParams(template.parameters, storedParams));

    const signal = this.resuming.get(pipelineId)?.signal;
    signal?.throwIfAborted();
    // A pause request the walker never reached (it was inside the last node
    // when the run ended) would otherwise fire on the first boundary of THIS
    // walk and pause it before it did anything.
    const meta = { ...((await this.getPipeline(pipelineId))?.metadata ?? {}) } as Record<string, unknown>;
    // Older runs predate the explicit plan link. Establish it on an approved
    // resume so their existing items also update the coordinator's visible plan.
    const published = (await sessionRepository.findById(pipeline.sessionId))?.metadata?.workPlan;
    const currentPlan = published ? workPlanStateSchema.parse(published).current : null;
    const linkPlan = !meta.workPlanId && currentPlan && !currentPlan.sourcePipelineId;
    if (linkPlan) meta.workPlanId = currentPlan.id;
    if (meta.pauseRequested || meta.resumeAfter || linkPlan) {
      const { pauseRequested: _drop, resumeAfter: _date, deferredItemId: _item, deferredReason: _reason, deferredWakeError: _wake, ...rest } = meta;
      signal?.throwIfAborted();
      await this.updatePipeline(pipelineId, { metadata: rest });
    }

    // Rewind: anything recorded after the target describes a walk that is being
    // replaced. Dropping it keeps "resume from the newest" honest.
    if (opts.fromSeq != null) {
      signal?.throwIfAborted();
      await pipelineRepository.deleteCheckpointsAfter(pipelineId, checkpoint.seq);
    }
    // A deliberate rewind runs the stage afresh; otherwise the interrupted
    // attempt continues, with its CLI conversation and its progress.
    const environment = meta.environmentBlock as { nodeKey?: string; itemId?: string | null; reason?: string } | undefined;
    const recheckEnvironment = opts.fromSeq == null && environment?.nodeKey === resumeState.cursor
      && (environment.itemId ?? null) === (resumeState.currentItemId ?? null);
    if (recheckEnvironment) {
      context = { ...context, metadata: { ...context.metadata, environmentRecheck: environment } };
    }
    const policy = meta.coordinatorRequest as { nodeKey?: string; itemId?: string | null; reason?: string } | undefined;
    const profile = meta.permissionProfile as { profile?: { executionScope?: string }; approvedBy?: string } | undefined;
    const recheckPolicy = opts.fromSeq == null && policy?.nodeKey === resumeState.cursor
      && (policy.itemId ?? null) === (resumeState.currentItemId ?? null)
      && /Policy enforcement requires repair:/.test(policy.reason ?? '')
      && profile?.approvedBy === pipeline.userId && profile.profile?.executionScope === 'run';
    if (recheckPolicy) context = { ...context, metadata: { ...context.metadata, policyRecheck: policy } };
    if (opts.freshAttempt || recheckEnvironment || recheckPolicy) {
      resumeState.attemptId = undefined;
      resumeState.partial = undefined;
    }

    signal?.throwIfAborted();
    await this.updatePipeline(pipelineId, { status: 'running', currentNodeKey: resumeState.cursor, summary: `Resumed from stage ${resumeState.cursor}.` });
    if (signal?.aborted) {
      await this.updatePipeline(pipelineId, { status: 'paused', summary: 'Pipeline replay cancelled.' });
      signal.throwIfAborted();
    }
    coreLogger.info(
      { pipelineId, fromSeq: checkpoint.seq, nodeKey: resumeState.cursor },
      'Resuming pipeline from checkpoint',
    );
    opts.onResumed?.();

    return this.runGraph({
      pipeline: { ...pipeline, status: 'running' },
      graph,
      built,
      template,
      paramVars,
      description: pipeline.description ?? '',
      title: pipeline.title,
      context,
      rootAgentId: pipeline.rootAgentId,
      sessionId: pipeline.sessionId,
      resumeState,
    });
  }

  async stop(pipelineId: string, actor?: { userId: string; event: string }): Promise<boolean> {
    this.clearResumeWatchdog(pipelineId);
    this.resuming.get(pipelineId)?.abort(new Error('Pipeline replay cancelled'));
    const pipeline = await this.getPipeline(pipelineId);
    if (!pipeline || pipeline.status === 'completed' || pipeline.status === 'failed') {
      return false;
    }

    await this.updatePipeline(pipelineId, {
      status: 'stopped',
      summary: actor ? 'Pipeline stopped by user; resume from the saved stage checkpoint.' : 'Pipeline stopped; resume from the saved stage checkpoint.',
      metadata: { ...pipeline.metadata, interruption: { reason: actor ? 'explicit_user_stop' : 'pipeline_stop', actor: actor?.userId ?? 'system_or_unknown', event: actor?.event ?? 'pipeline_stop', at: new Date().toISOString(), checkpoint: { nodeKey: pipeline.currentNodeKey } } },
    });
    this.controllers.get(pipelineId)?.abort(new Error(actor ? `user_stop:${actor.userId}` : 'Pipeline stopped'));

    // Interrupted nodes are rerun from their saved boundary on resume.
    for (const node of await this.getNodes(pipelineId)) {
      if (node.status === 'running' || node.status === 'awaiting_approval') {
        await this.updateNode(node.id, { status: 'pending' });
      }
    }

    return true;
  }

  /**
   * Parse QA validation output into a structured result.
   *
   * Resolution order (most reliable → fuzziest):
   *   1. Strict JSON (with or without code fences) — what well-prompted
   *      agents emit when asked for a `{"passed":bool,...}` deliverable.
   *   2. Inline JSON keys (`"passed": true|false`) anywhere in prose.
   *   3. Prose verdict keywords matching the seed-template wording —
   *      `Overall status: PASS|FAIL|PASS WITH NOTES`,
   *      `Rate overall quality: Excellent|Good|Needs Work|Critical Issues`,
   *      bare `PASS` / `FAIL` headlines.
   *
   *   Why (3) exists: the built-in "Full Development Cycle" template
   *   prompts the agent to emit those exact verdicts in prose, not JSON.
   *   Without (3), the retry loop silently no-ops on a failing QA stage
   *   because `parseQAResult` returns null → `while (qaResult && ...)`
   *   short-circuits and the pipeline marks the stage "complete".
   */
  /**
   * Persist a QA verdict to the verification evidence ledger. Best-effort: a
   * ledger write must never break the pipeline, so failures are logged and
   * swallowed. Append-only — every verdict (initial + each retry) is a row.
   */
  /**
   * Evidence gate for a stage that DECLARED what it is for — leaving files
   * behind (`producesArtifacts`), executing something (`runsCommands`), or
   * both. Throws when the stage did none of what it declared, so the caller's
   * existing error path marks the stage — and the pipeline — failed. Without
   * this a "Full Development Cycle" reports seven green stages over an empty
   * workspace, which is the exact failure this gate exists for
   * (docs/plans/pipeline-evidence-gate.md).
   *
   * Three deliberate non-behaviours:
   * - An UNDECLARED stage is never gated and never even writes a row. Research
   *   and review stages legitimately write nothing.
   * - `counters === null` means "we could not measure", NOT "it did nothing" —
   *   it passes, loudly, and records `passed: true` with the gap named. Failing
   *   work that actually succeeded is the worse error (the standing guidance on
   *   `deriveCodeDiffScorer`).
   * - The ledger write is best-effort and never breaks a run, matching
   *   `recordQaEvidence`. The gate decision itself does NOT depend on it.
   */
  private async assertStageEvidence(args: {
    sessionId: string;
    pipelineId: string;
    stageName: string;
    checkScope?: string;
    declared: StageDeclaration | undefined;
    counters: SideEffectCounters | null;
    /** Workspace state captured before the stage ran — see `snapshotStage`. */
    before?: WorkspaceSnapshot | null;
    /** Root the stage's worker writes to, re-walked here for the "after" side. */
    workspaceRoot?: string | null;
    context?: AgentContext;
    /** Told whether the stage's workspace snapshot could see the files (evidence hooks only). */
    onObserved?: (seen: boolean) => void;
  }): Promise<void> {
    const declared: StageDeclaration = {
      producesArtifacts: args.declared?.producesArtifacts,
      runsCommands: args.declared?.runsCommands,
      readOnly: args.declared?.readOnly,
    };
    if (!declared.producesArtifacts && !declared.runsCommands && !declared.readOnly) {
      args.onObserved?.(false);
      return;
    }

    const { counters, stageName, pipelineId } = args;
    const measured = counters !== null;

    // The "after" side of the snapshot. Taken here rather than at the call site
    // so it is impossible to gate on a stale reading: this runs immediately
    // before the decision that uses it.
    const after = args.before && args.workspaceRoot ? await snapshotWorkspace(args.workspaceRoot, { context: args.context }) : null;
    // The declaration decides how the diff is SCORED, not what the walk records:
    // a snapshot that hides files can never be re-scored, and two snapshots taken
    // under different rules cannot be compared at all.
    const filesTouched = countChangedFiles(args.before ?? null, after, {
      countPackages: declared.producesArtifacts === true,
      countIgnored: declared.producesArtifacts === true,
    });
    args.onObserved?.(filesTouched !== null);

    const failure = stageEvidenceFailure(declared, counters, filesTouched);
    const passed = failure === null;

    try {
      await verificationEvidenceRepository.record({
        sessionId: args.sessionId,
        pipelineId,
        stage: stageName,
        kind: 'side_effect',
        passed,
        detail: {
          ...(args.checkScope ? { checkScope: args.checkScope } : {}),
          // Recorded even when null, so a later reader can tell "the snapshot
          // said nothing changed" from "there was no snapshot" — the two reasons
          // a counters-only failure can happen.
          filesTouched,
          ...(failure ? { reason: failure } : {}),
          ...(measured
            ? {
                filesChanged: counters.filesChanged,
                toolCalls: counters.toolCalls,
                commandsRun: counters.commandsRun,
                toolErrors: counters.toolErrors,
                byName: counters.byName,
              }
            : {
                // Two different states, and conflating them makes the ledger
                // contradict itself. A counter-less worker is normally passed
                // ungated — but the snapshot alone can still condemn it
                // (`readOnly`), and labelling THAT row "not gated" would leave a
                // reader looking at a failed row that claims nothing judged it.
                unavailable: passed
                  ? 'worker exposed no side-effect counters — not gated'
                  : 'worker exposed no side-effect counters — gated on the workspace snapshot alone',
                ...(failure ? { reason: failure } : {}),
              }),
        },
      });
    } catch (err) {
      coreLogger.warn({ err: (err as Error).message, pipelineId, stage: stageName }, 'Failed to record side-effect verification evidence');
    }

    if (!measured && !failure) {
      // The snapshot can still have seen the work even when the worker exposed
      // no tally (a CLI worker). That is a measured pass, not an ungated one —
      // worth distinguishing in the log, because "ungated" is a gap to fix and
      // this is not.
      //
      // Guarded on `!failure` so a rule the SNAPSHOT can decide by itself still
      // bites here: `readOnly` needs no counters, and returning early on a
      // counter-less worker is what let a CLI QA stage edit the deliverable it
      // was validating and pass.
      if (filesTouched !== null && filesTouched > 0) {
        coreLogger.info(
          { pipelineId, stage: stageName, filesTouched },
          'Stage exposed no counters, but the workspace shows its work — passing on filesystem evidence',
        );
      } else {
        coreLogger.warn(
          { pipelineId, stage: stageName, filesTouched },
          'Stage made a declaration but its worker exposed no counters — passing ungated (unknown is not zero)',
        );
      }
      return;
    }

    if (failure) {
      if (declared.readOnly && filesTouched !== null && filesTouched > 0) throw new StageReadOnlyViolation(failure);
      throw new StageContractError(
        `Stage "${stageName}" did not do what it declared: ${failure}. ` +
          `Reporting it complete would claim work that did not happen.`,
      );
    }
  }

  /**
   * The workspace root this session's stage workers actually write to.
   *
   * `WorkspaceFS.forSession` is the shared resolver — a dev-mode session with a
   * `projectPath` runs its agents inside that project, everyone else gets the
   * per-user nested workspace. Reused rather than reimplemented so the gate can
   * never snapshot a different directory than the one the worker wrote to; a
   * mismatch would report "workspace unchanged" for every stage.
   *
   * Resolved once per pipeline run: it cannot change mid-run, and the session
   * lookup is a DB round-trip we do not need per stage.
   */
  private async resolveWorkspaceRoot(sessionId: string, context: AgentContext): Promise<string | null> {
    try {
      const session = await sessionRepository.findById(sessionId);
      if (!session) return null;
      const environment = executionEnvironmentFor({ ...context, metadata: (session.context ?? {}) as Record<string, unknown> });
      if (environment?.backend === 'ssh') return (session.context as { projectPath?: string } | null)?.projectPath ?? environment.roots[0];
      return WorkspaceFS.forSession(session, { space: context.space ?? null }).root;
    } catch (err) {
      coreLogger.warn({ err: (err as Error).message, sessionId }, 'Could not resolve workspace root for the evidence gate');
      return null;
    }
  }

  /**
   * The "before" half of a stage's filesystem evidence.
   *
   * Only walks the tree for a stage that DECLARED it produces artifacts —
   * everything else is not gated, so the scan would be pure cost.
   */
  private async snapshotStage(
    declared: StageDeclaration | undefined,
    workspaceRoot: string | null,
    context: AgentContext,
  ): Promise<WorkspaceSnapshot | null> {
    // Both declarations need the filesystem: one to prove work happened, the
    // other to prove it did not.
    if (!workspaceRoot || !(declared?.producesArtifacts || declared?.readOnly)) return null;
    return snapshotWorkspace(workspaceRoot, { context });
  }

  /**
   * Parse a QA/review stage's output and hold its verdict to account.
   *
   * Wraps `parseQAResult` so every verdict — both run loops, both the initial
   * pass and each retry — goes through one chokepoint. A PASSING verdict that
   * cannot account for the stages it covered (`auditVerdictFailure`) is
   * downgraded to a failure carrying the gate's reason, which puts it on the
   * existing retry path instead of turning the pipeline green.
   *
   * `scope` is the artifact-producing stages completed before this auditor,
   * derived from the DECLARED `producesArtifacts` flag rather than inferred
   * from stage names — same discipline as `stageEvidenceFailure`.
   *
   * Returns null when the output carried no parseable verdict at all; callers
   * already treat that as "no QA signal" and skip the retry loop.
   */
  private async gateQaVerdict(
    output: string,
    scope: AuditScopeStage[],
    evidence: { sessionId: string; pipelineId: string; stageName: string; checkScope?: string; repairAttempt?: number },
    acceptance: string[] = [],
  ): Promise<QAValidationResult | null> {
    // Which verdict repair produced this reply, if any — recorded on every
    // audit row so a reader can tell a first answer from a re-asked block.
    const repairDetail = evidence.repairAttempt ? { repairAttempt: evidence.repairAttempt } : {};
    let parsed = this.parseQAResult(output);
    if (!parsed) {
      // A `qa_validation` stage that emits nothing parseable used to mean "no QA
      // signal — skip the retry loop", which let an auditor opt itself out of
      // being audited simply by not answering the question. Measured: a QA stage
      // ended with a prose "**Verdict:** implementation is correct" instead of
      // the requested JSON, so `audit_coverage` never fired and the pipeline
      // went green on an unexamined verdict.
      //
      // Treated as a FAILED audit gate: the deliverable may be perfectly fine,
      // it is the report that is unusable, so this takes the auditor-only
      // verdict-repair path (`auditGateFailed`) rather than re-running the
      // implementation. The row is still written as a failed `audit_coverage`
      // check — a verdict nobody could read must never stand as the newest
      // evidence for its scope — but tagged `fault: 'report'`, because it is
      // not a passing verdict and `rubberStampRate` must not count it as one.
      const reason =
        'the stage produced no machine-readable verdict. Emit the required ```json block with ' +
        'passed / confidence / issues / feedback / whatIDidNotCheck — a verdict nobody can read ' +
        'cannot be audited, and an unaudited pass is not a pass.';
      coreLogger.warn(
        { pipelineId: evidence.pipelineId, stage: evidence.stageName },
        'QA stage emitted no parseable verdict — treating as an audit-gate failure',
      );
      try {
        await verificationEvidenceRepository.record({
          sessionId: evidence.sessionId,
          pipelineId: evidence.pipelineId,
          stage: evidence.stageName,
          kind: 'audit_coverage',
          passed: false,
          detail: { reason, source: 'unparseable', fault: 'report', ...repairDetail, scope: coverageScope(scope).map((s) => s.name), ...(evidence.checkScope ? { checkScope: evidence.checkScope } : {}) },
        });
      } catch (err) {
        coreLogger.warn({ err: (err as Error).message }, 'Failed to record unparseable-verdict evidence');
      }
      return { passed: false, issues: [reason], feedback: reason, retryCount: 0, auditGateFailed: true, auditGateReason: 'unparseable' };
    }

    parsed = await applyDecisionQaVerdict(output, parsed);

    // A pass that reports one of the item's own criteria as NOT met is the
    // auditor's finding that the work falls short, not a report fault: it goes
    // back to the builder like any failed verdict.
    const unmet = parsed.passed && parsed.source === 'json' ? unmetCriteria(parsed, acceptance) : [];
    if (unmet.length > 0) {
      parsed = {
        ...parsed,
        passed: false,
        issues: [...parsed.issues, ...unmet.map((c) => `${UNMET_CRITERION_PREFIX}${c}`)],
      };
    }

    void this.recordQaEvidence(evidence.sessionId, evidence.pipelineId, evidence.stageName, parsed, evidence.checkScope);

    const failure = auditVerdictFailure(parsed, scope, acceptance);
    if (!parsed.passed) return parsed;
    const uncovered = uncoveredStages(parsed, coverageScope(scope));
    const doubted = unaddressedDoubt(parsed, scope);
    // `report` (a verdict repair) only when nothing but the auditor's own
    // self-description is missing; see `auditFault` for why every other
    // reason, criteria included, needs a real re-audit.
    const fault = auditFault(parsed, scope, acceptance, this.parseProseVerdict(output)?.passed === false);

    try {
      await verificationEvidenceRepository.record({
        sessionId: evidence.sessionId,
        pipelineId: evidence.pipelineId,
        stage: evidence.stageName,
        kind: 'audit_coverage',
        passed: failure === null,
        confidence: parsed.confidence ?? null,
        detail: {
          ...(evidence.checkScope ? { checkScope: evidence.checkScope } : {}),
          scope: coverageScope(scope).map((s) => s.name),
          doubtScope: scope.filter((s) => s.confidence === 'low').map((s) => s.name),
          uncovered,
          unaddressedDoubt: doubted,
          source: parsed.source ?? 'unknown',
          whatIDidNotCheck: parsed.whatIDidNotCheck ?? [],
          ...(acceptance.length > 0 ? { acceptance, criteria: parsed.criteria ?? [] } : {}),
          ...(failure ? { reason: failure, fault } : {}),
          ...repairDetail,
        },
      });
    } catch (err) {
      coreLogger.warn(
        { err: (err as Error).message, pipelineId: evidence.pipelineId, stage: evidence.stageName },
        'Failed to record audit-coverage verification evidence',
      );
    }

    if (!failure) {
      // No silent caps: a pass that never went through the structured tier was
      // exempt from the thin-verdict rules. Say so, rather than let a degraded
      // parse read as a fully-gated pass.
      if (parsed.source !== 'json') {
        coreLogger.warn(
          { pipelineId: evidence.pipelineId, stage: evidence.stageName, source: parsed.source ?? 'unknown' },
          'Audit gate passed a verdict that never reached the structured tier — thin-verdict rules did not apply',
        );
      }
      return parsed;
    }

    coreLogger.warn(
      { pipelineId: evidence.pipelineId, stage: evidence.stageName, failure, fault },
      fault === 'coverage'
        ? 'Audit-coverage gate rejected a passing verdict — re-running the auditor'
        : 'Audit gate rejected an incomplete verdict block — asking the auditor to repair it',
    );
    return {
      ...parsed,
      passed: false,
      auditGateFailed: true,
      auditGateReason: fault ?? 'coverage',
      feedback: `Your PASS verdict was rejected: ${failure}\n\n${parsed.feedback}`.trim(),
      issues: [...parsed.issues, failure],
    };
  }

  /**
   * Run the project's evidence hooks for this stage and record each result
   * beside the QA verdict (`verification_evidence`, kind `pre_verify`, same
   * `checkScope` as the auditor's rows).
   *
   * `failed` means at least one hook ran and did not pass: work the stage
   * before can fix. `blocked` means a hook could not run at all (permission,
   * shell policy, a misconfigured command, an unresolvable workspace): only the
   * operator can fix that, so the run pauses rather than spending a repair.
   * `stopped` is set when the run was cancelled while the hooks ran.
   *
   * No hooks for this project → `{ results: [] }` and nothing is recorded, so
   * a run without hooks behaves exactly as it did before they existed.
   */
  private async runStageEvidence(args: {
    pipeline: Pipeline;
    node: PipelineNodeRow;
    sessionId: string;
    context: AgentContext;
    role: string;
    hostServices?: boolean;
    checkScope: string;
    repair: number;
    pins?: ReadonlyMap<string, string | null>;
  }): Promise<{ results: EvidenceHookResult[]; failed: boolean; blocked?: string; unmatched?: string; stopped?: { pipelineId: string; result: string } }> {
    const { pipeline, node } = args;
    let hooks: ReturnType<typeof configuredEvidenceHooks>;
    try {
      hooks = configuredEvidenceHooks();
    } catch (err) {
      return { results: [], failed: false, blocked: `The agent.evidenceHooks setting is invalid: ${(err as Error).message}` };
    }
    // No hooks: nothing is read, run or recorded, exactly as before hooks existed.
    if (hooks.length === 0) return { results: [], failed: false };
    const signal = this.signals.get(pipeline.id);
    let results: EvidenceHookResult[];
    let unmatched: string | undefined;
    try {
      ({ results, unmatched } = await runEvidenceHooks(
        { userId: args.context.userId, sessionId: args.sessionId, workspaceId: args.context.workspaceId, space: args.context.space, role: args.role, hostServices: args.hostServices },
        { hooks, signal, pins: args.pins },
      ));
    } catch (err) {
      return { results: [], failed: false, blocked: `Evidence hooks could not be resolved: ${(err as Error).message}` };
    }
    if (unmatched) {
      recordRunEvent({ runId: args.sessionId, subject: 'pipeline', subjectId: pipeline.id, event: 'result', payload: { source: 'evidence-hooks', unmatched } });
      return { results, failed: false, unmatched };
    }
    if (signal?.aborted) return { results, failed: false, stopped: { pipelineId: pipeline.id, result: 'Pipeline stopped while its evidence hooks ran.' } };
    for (const result of results) {
      try {
        await verificationEvidenceRepository.record({
          sessionId: args.sessionId,
          pipelineId: pipeline.id,
          stage: node.name,
          kind: 'pre_verify',
          passed: result.passed,
          detail: {
            checkScope: args.checkScope,
            hook: result.name,
            command: result.command,
            exitCode: result.exitCode,
            durationMs: result.durationMs,
            timedOut: result.timedOut,
            outputExcerpt: result.outputExcerpt,
            evidenceRepair: args.repair,
            ...(result.reason ? { reason: result.reason } : {}),
            ...(result.refused ? { refused: true } : {}),
          },
        });
      } catch (err) {
        // The ledger is the record, not the decision: the gate below still
        // acts on the result even when it could not be written.
        coreLogger.warn({ err: (err as Error).message, pipelineId: pipeline.id, stage: node.name, hook: result.name }, 'Failed to record evidence-hook result');
      }
    }
    const refused = results.find((result) => result.refused);
    if (refused) return { results, failed: false, blocked: `Evidence hook "${refused.name}" (\`${refused.command}\`${refused.root ? `, root ${refused.root}` : ''}) could not run: ${refused.reason ?? 'unknown reason'} ${HOOK_SCOPE_NOTE}` };
    return { results, failed: results.some((result) => !result.passed) };
  }

  private async recordQaEvidence(
    sessionId: string,
    pipelineId: string,
    stage: string,
    qaResult: QAValidationResult,
    checkScope?: string,
  ): Promise<void> {
    try {
      await verificationEvidenceRepository.record({
        sessionId,
        pipelineId,
        stage,
        kind: 'qa_verdict',
        passed: qaResult.passed,
        confidence: qaResult.confidence ?? null,
        detail: {
          ...(checkScope ? { checkScope } : {}),
          issues: qaResult.issues,
          feedback: qaResult.feedback,
          retryCount: qaResult.retryCount,
          ...(qaResult.criteria ? { criteria: qaResult.criteria } : {}),
        },
      });
    } catch (err) {
      coreLogger.warn({ err: (err as Error).message, pipelineId, stage }, 'Failed to record QA verification evidence');
    }
  }

  private parseQAResult(output: string): QAValidationResult | null {
    // (1) Strict JSON parse. Scan EVERY fenced block (plus the bare-string
    // fallback) and take the first that yields an object with a boolean
    // `passed` — a QA/code-review report often has a code block ABOVE its
    // verdict, so matching only the first fence would parse the wrong block.
    const candidates = verdictFenceBodies(output);
    // Fenced blocks in reply order; the bare-output fallback is appended after,
    // and tier 1b reverses only the fenced slice (see there).
    const fencedCount = candidates.length;
    // Whole output, when the model emitted bare JSON and nothing else. An
    // unfenced object INSIDE prose is deliberately not a candidate: a report
    // quoting a payload from the audited work on its own line (a moderation
    // result, a review bot's {"verdict":"approve"}) would otherwise reach the
    // alias tier ahead of the prose tier and turn the auditor's FAIL into a pass.
    candidates.push(output.trim());
    for (const jsonStr of candidates) {
      try {
        const parsed = JSON.parse(jsonStr);
        if (typeof parsed.passed === 'boolean') {
          return {
            passed: parsed.passed,
            issues: Array.isArray(parsed.issues) ? parsed.issues : [],
            feedback: typeof parsed.feedback === 'string' ? parsed.feedback : '',
            retryCount: typeof parsed.retryCount === 'number' ? parsed.retryCount : 0,
            confidence: normalizeConfidence(parsed.confidence),
            whatIDidNotCheck: normalizeStringList(parsed.whatIDidNotCheck),
            criteria: normalizeCriteria(parsed.criteria),
            source: 'json',
          };
        }
      } catch { /* try the next candidate */ }
    }

    // (1b) A structured block that answers the question under different field
    // names. Measured 2026-08-21: a QA stage emitted a fenced `json` verdict of
    // its own shape — `{"verdict": "approve", "blockers": [], "summary": ...}` —
    // and the gate threw it away as "no machine-readable verdict", re-ran the
    // whole audit three times at ~430k tokens a visit and killed the run on the
    // token pool without ever judging the substance. The block WAS machine
    // readable; only the key names differed. Rejecting a parseable verdict over
    // vocabulary is the gate failing, not the auditor.
    //
    // Runs as a second pass so a literal `passed` block anywhere in the reply
    // still wins, and stays inside the structured tier: the thin-verdict rules
    // apply to it, and the fields it lacks are exactly what the retry asks for.
    // LAST block wins here, unlike tier 1: the contract asks for the verdict as
    // the last thing in the reply, and an alias key is common enough in
    // incidental JSON (`{"status": "ok"}` from a health check, `{"result":
    // "success"}` from a test summary) that taking the first match would read a
    // quoted payload as the verdict.
    // Reverse the FENCED slice only. Reversing the whole list would put the
    // bare-output fallback first, which is the opposite of what the comment
    // above promises — harmless only while a reply containing fences never
    // parses as bare JSON, and quietly wrong for whoever relies on the order.
    for (const jsonStr of [...candidates.slice(0, fencedCount).reverse(), ...candidates.slice(fencedCount)]) {
      try {
        const alias = aliasVerdict(JSON.parse(jsonStr));
        if (alias) return alias;
      } catch { /* try the next candidate */ }
    }

    // (2) Inline `"passed": true|false` anywhere in prose
    const passedMatch = output.match(/"passed"\s*:\s*(true|false)/);
    if (passedMatch) {
      const passed = passedMatch[1] === 'true';
      const issuesMatch = output.match(/"issues"\s*:\s*\[([\s\S]*?)\]/);
      const feedbackMatch = output.match(/"feedback"\s*:\s*"([\s\S]*?)"/);
      return {
        passed,
        issues: issuesMatch
          ? issuesMatch[1].split(',').map(s => s.trim().replace(/^"|"$/g, '')).filter(Boolean)
          : [],
        // Same reason as the prose tier: an empty `feedback` gives the
        // audit-coverage gate nothing to match, so a verdict whose feedback
        // field did not parse falls back to the report itself rather than to
        // an empty string that would read as "named nothing".
        feedback: feedbackMatch ? feedbackMatch[1] : output.slice(0, 2000),
        retryCount: 0,
        confidence: parseConfidence(output),
        source: 'inline',
      };
    }

    // (3) Prose verdict patterns — matches the wording the built-in
    //     templates ask the QA / Code Review agents to emit.
    const proseVerdict = this.parseProseVerdict(output);
    if (proseVerdict) return proseVerdict;

    coreLogger.debug({ outputSnippet: output.slice(0, 200) }, 'Could not parse QA validation output (no JSON, no prose verdict)');
    return null;
  }

  /**
   * Extract pass/fail verdict from prose. Returns null if no recognizable
   * verdict was found. Failing verdicts capture an issues list from common
   * markdown headings (`## Issues`, `### Issues`, `**Issues:**`, etc.) so
   * the retry prompt has actionable feedback to inject into the
   * implementation stage.
   */
  private parseProseVerdict(output: string): QAValidationResult | null {
    // Negative verdicts win over positive — a stage that says "mostly good
    // but FAIL on X" should retry, not pass.
    const NEGATIVE_PATTERNS = [
      /Overall\s+status\s*:\s*FAIL\b/i,
      /Overall\s+status\s*:\s*PASS\s+WITH\s+NOTES\b/i, // treat as failure → retry
      /Rate\s+overall\s+quality\s*:\s*(?:Needs\s+Work|Critical\s+Issues)\b/i,
      /Overall\s+quality\s*:\s*(?:Needs\s+Work|Critical\s+Issues)\b/i,
      /\bVerdict\s*:\s*(?:fail|reject|not\s+ready)\b/i,
      /^[#*\s]*FAIL\b/im,
    ];
    const POSITIVE_PATTERNS = [
      /Overall\s+status\s*:\s*PASS\b(?!\s+WITH\s+NOTES)/i,
      /Rate\s+overall\s+quality\s*:\s*(?:Excellent|Good)\b/i,
      /Overall\s+quality\s*:\s*(?:Excellent|Good)\b/i,
      /\bVerdict\s*:\s*(?:pass|approve|ready)\b/i,
      /^[#*\s]*PASS\b/im,
    ];

    const hasNegative = NEGATIVE_PATTERNS.some(rx => rx.test(output));
    const hasPositive = POSITIVE_PATTERNS.some(rx => rx.test(output));

    if (!hasNegative && !hasPositive) return null;

    const passed = hasNegative ? false : true;

    // Pull an issues bullet list from common heading shapes if the verdict
    // is negative — gives the retry prompt something concrete to act on.
    let issues: string[] = [];
    if (!passed) {
      const issuesSection = output.match(
        /(?:^|\n)\s*(?:#{1,4}\s+|\*\*)\s*(?:Issues\s+found|Issues|Critical\s+Issues|Problems|Findings)\b[^\n]*\n([\s\S]*?)(?=\n\s*(?:#{1,4}\s+|\*\*[A-Z])|\n\s*$|$)/i,
      );
      if (issuesSection) {
        issues = issuesSection[1]
          .split('\n')
          .map(line => line.replace(/^\s*[-*•]\s*/, '').trim())
          .filter(line => line.length > 0 && !line.startsWith('#'))
          .slice(0, 20);
      }
    }

    return {
      passed,
      issues,
      // The prose report IS the verdict's reasoning, on a pass as much as on a
      // failure. It used to be dropped for a pass (nothing read it), but the
      // audit-coverage gate matches the audited stage names against `feedback`
      // — blanking it here would reject every honest prose audit for naming
      // nothing, the one outcome worse than no gate.
      feedback: output.slice(0, 2000),
      retryCount: 0,
      confidence: parseConfidence(output),
      source: 'prose',
    };
  }

  /**
   * Run one `step` node: approval gate, worker spawn, evidence gate, persist.
   *
   * Returns `{ stopped }` when the pipeline must end here (user stopped it, or
   * the node failed) — the caller returns that verbatim, so every exit still
   * goes through one place.
   */
  private async pauseForCoordinator(pipeline: Pipeline, node: PipelineNodeRow, reason: string, attemptId: string, itemId: string | null, action = 'Use root get_work_plan/update_work_plan or correct the coordinator-owned criterion, then resume the saved attempt.') {
    const current = await this.getPipeline(pipeline.id);
    const summary = `Coordinator action required at "${node.name}": ${reason}`;
    await this.updateNode(node.id, { status: 'pending', error: reason });
    await this.updatePipeline(pipeline.id, { status: 'paused', summary, metadata: { ...current?.metadata,
      coordinatorRequest: { nodeKey: node.nodeKey, attemptId, itemId, reason, action } } });
    return { pipelineId: pipeline.id, result: summary };
  }

  private async pauseForEnvironment(pipeline: Pipeline, node: PipelineNodeRow, reason: string, attemptId: string, itemId: string | null) {
    const current = await this.getPipeline(pipeline.id);
    const summary = `Environment blocked at "${node.name}". Repair the required toolchain/service, then resume the saved attempt. ${reason}`;
    await this.updateNode(node.id, { status: 'pending', error: reason });
    await this.updatePipeline(pipeline.id, { status: 'paused', summary, metadata: { ...current?.metadata,
      environmentBlock: { nodeKey: node.nodeKey, attemptId, itemId, reason, at: new Date().toISOString() } } });
    recordRunEvent({ runId: pipeline.sessionId, subject: 'pipeline_node', subjectId: node.nodeKey,
      event: 'reconcile', payload: { pipelineId: pipeline.id, attemptId, itemId, reason, reasonKind: 'environment' } });
    return { pipelineId: pipeline.id, result: summary };
  }

  private async runStepNode(args: {
    retryContract?: boolean;
    environmentRecheckCorrection?: boolean;
    pipeline: Pipeline;
    node: PipelineNodeRow;
    declared: ReturnType<typeof buildStagesFromTemplate>[number];
    stageTemplate: StageTemplate;
    input: string;
    stageContext: string;
    graph: PipelineGraph;
    context: AgentContext;
    registry: ModelRegistry;
    workspaceRoot: string | null;
    rootAgentId: string;
    title: string;
    reviewModels?: ReviewModelLedger;
    /** This stage attempt (`WalkState.attemptId`): its CLI conversation and its approvals. */
    attemptId: string;
    itemId: string | null;
    itemTitle?: string | null;
    startReason?: string;
    /** The checkpoint the attempt was entered from; its progress is kept there. */
    checkpoint?: { seq: number; state: Record<string, unknown> };
    /** What this attempt said before an earlier interruption. */
    partial?: StagePartial;
    /** Told whether the stage's workspace snapshot could see the files (evidence hooks only). */
    onObserved?: (seen: boolean) => void;
  }): Promise<{ output: string; raw: string; contractFailure?: string; stopped?: { pipelineId: string; result: string } }> {
    const { pipeline, node, declared, stageTemplate, stageContext, context, registry, workspaceRoot, title, attemptId, itemId, checkpoint } = args;
    let input = args.partial ? `${incompleteAttemptNote(args.partial.text)}\n\n${args.input}` : args.input;
    const policyRecheck = context.metadata?.policyRecheck as { nodeKey?: string; itemId?: string | null; reason?: string } | undefined;
    if (policyRecheck?.nodeKey === node.nodeKey && (policyRecheck.itemId ?? null) === itemId) {
      input = `PERMISSION RECHECK: The owner has approved run-wide shell work, including network/credential use, with no command list. Read the current get_cli_run_context. The previous refusal is historical, not a current permission decision. Perform the required verification using the current scope and report its actual result. Do not stop solely because an earlier command was refused or a legacy command list is empty. Honor any new refusal; do not repeat denied calls or redo completed implementation.\nPrevious policy report (historical): ${policyRecheck.reason}\n\n${input}`;
    }
    const recheck = context.metadata?.environmentRecheck as { nodeKey?: string; itemId?: string | null; reason?: string } | undefined;
    if (recheck?.nodeKey === node.nodeKey && (recheck.itemId ?? null) === itemId) {
      input = `ENVIRONMENT RECHECK: The user resumed after a recorded environment failure. This is a fresh stage attempt. The prior failure is historical, not evidence of the current runtime. Run the previously blocked required command now using the current sandbox, and use its new exit code/output. Do not re-pause by quoting the old report. If it still fails, report the fresh command, cwd, error and time. A workstation run cannot substitute for this stage's sandbox execution. Do not redo completed implementation or unrelated stages.\nPrevious environment report (historical): ${recheck.reason}\n\n${input}`;
      const current = await this.getPipeline(pipeline.id);
      await this.updatePipeline(pipeline.id, { metadata: { ...current?.metadata,
        environmentBlock: { ...current?.metadata?.environmentBlock as object, nodeKey: node.nodeKey, itemId, attemptId, recheckingAt: new Date().toISOString() } } });
    }
    const rootAgent = getAgentService();
    const sessionId = pipeline.sessionId;
    // Progress of this attempt, on its checkpoint: a restart or a cold retry
    // gets it back as INCOMPLETE output, never as the stage's result.
    let stageReport = '';
    if (declared.readOnly) input = 'READ-ONLY STAGE: Do not edit product files, the contract/plan document, or the visible work plan. Put all evidence and proposed plan updates in your report/handoff for the coordinator to record. A brief asking to update the plan does not authorize this stage to write it.\n\n' + input;
    let partialText = args.partial?.text ?? '';
    let partialWrite: Promise<unknown> = Promise.resolve();
    const savePartial = (text: string | null) => {
      if (!checkpoint) return;
      const { partial: _old, ...state } = checkpoint.state;
      const next = text ? { ...state, partial: { attemptId, itemId, text: text.slice(-20_000), at: new Date().toISOString() } satisfies StagePartial } : state;
      partialWrite = partialWrite.then(() => pipelineRepository.updateCheckpointState(pipeline.id, checkpoint.seq, next))
        .catch((err: unknown) => coreLogger.error({ err, pipelineId: pipeline.id, stage: node.name }, 'Could not save the stage attempt progress'));
    };
    /** Workers this attempt spawned: only their own permission requests are this stage's. */
    const workerIds = new Set<string>();

    // The row holds the LATEST run: an earlier item's report must not sit next
    // to this run's failure (#15).
    const stageStartedAt = new Date();
    this.clearResumeWatchdog(pipeline.id);
    const identity = { attemptId, itemId, itemTitle: args.itemTitle ?? null, attempt: node.visits, startReason: args.startReason ?? 'resume' };
    recordRunEvent({ runId: sessionId, subject: 'pipeline_node', subjectId: node.nodeKey, event: 'spawn',
      payload: { pipelineId: pipeline.id, name: node.name, ...identity } });
    await this.updateNode(node.id, { input, status: 'running', error: null, completedAt: null, output: null });

    rootAgent['emit']({
      type: 'pipeline_event',
      userId: pipeline.userId,
      sessionId,
      data: { ...identity, event: 'stage_started', pipelineId: pipeline.id, stageId: node.id, name: node.name, role: node.role, index: node.ordinal },
      timestamp: new Date(),
    });

    messageRepository.create({
      sessionId,
      role: 'system',
      content: `**${node.name}** (${node.role || 'agent'}) started${args.itemTitle ? ` for **${args.itemTitle}**` : ''} — attempt ${node.visits} (${identity.startReason})`,
      metadata: { ...identity, pipelineId: pipeline.id, stageId: node.id, pipelineEvent: 'stage_started' },
    }).catch((err: unknown) => coreLogger.error({ err }, 'background task failed in pipeline-manager'));

    let spentTokens = 0;
    let companionStageCap: number | undefined;
    try {
      if(pipeline.workspaceId)companionStageCap=await (await import('@/core/companion/scheduling')).reserveCompanionStage({userId:pipeline.userId,workspaceId:pipeline.workspaceId},sessionId,pipeline.id,node.maxTokens??undefined);
      // Resolve through the role’s topic, including its configured executor.
      const stageModel = await resolveStageModel(stageTemplate, getRoleConfig(node.role as AgentRole).defaultTopic, pipeline.userId ?? undefined, registry);
      const modelOverride = stageModel?.modelId;
      const latest = await this.getPipeline(pipeline.id);
      await this.updatePipeline(pipeline.id, { metadata: { ...latest?.metadata,
        stageProviders: { ...(latest?.metadata?.stageProviders as Record<string, unknown> ?? {}), [node.nodeKey]: {
          model: modelOverride, modelName: stageModel?.name, provider: stageModel?.provider, quota: 'unknown', updatedAt: new Date().toISOString(),
        } } } });
      const sameModel = args.reviewModels
        ? noteReviewModel(args.reviewModels, modelOverride, { auditor: declared.stageType === 'qa_validation', builder: !!declared.producesArtifacts })
        : null;
      if (sameModel) {
        coreLogger.warn({ pipelineId: pipeline.id, stage: node.name, model: sameModel }, 'QA stage runs on the same model as the implementation');
        messageRepository.create({
          sessionId,
          role: 'system',
          content: `**${node.name}** is reviewing on the same model that wrote the work (${sameModel}). ` +
            `A second opinion from the same model shares its blind spots — bind a different model to the ` +
            `**Verify** lane on the Topics page for an independent review.`,
          metadata: { pipelineId: pipeline.id, stageId: node.id, pipelineEvent: 'qa_same_model' },
        }).catch((err: unknown) => coreLogger.error({ err }, 'background task failed in pipeline-manager'));
      }
      const before = await this.snapshotStage(declared, workspaceRoot, context);

      let counters: SideEffectCounters | null = null;
      const result = await this.spawnWaitingForSlot(pipeline.id, () => rootAgent.spawnWorker(
        node.role,
        input,
        stageContext,
        {
          ...context,
          stageName: node.name,
          // Read by the `plan` tool to scope its writes to THIS pipeline. A
          // worker cannot be trusted to pass a pipeline id it was told.
          metadata: { ...(context.metadata ?? {}), pipelineId: pipeline.id, nodeKey: node.nodeKey,
            // One vendor CLI conversation per stage attempt: a stage re-run after
            // an approval or a restart (#20) resumes it instead of starting
            // over; a new attempt (next item, QA bounce, retry) starts fresh.
            resumeKey: `pipeline-${pipeline.id}:${node.nodeKey}:${attemptId}`,
            attemptId,
            // Opt-in per stage (`hostServices`): its shell gets host network and the Docker socket.
            ...(declared.hostServices ? { hostServices: true } : {}) },
        } as AgentContext,
        {
          ...(stageModel ? { model: stageModel.modelId, modelName: stageModel.name } : {}),
          toolIds: node.toolIds ?? declared.toolIds,
          // Held to the same declaration the evidence gate judges afterwards —
          // but BEFORE the model runs, against the tools it will actually hold.
          purpose: { producesArtifacts: declared.producesArtifacts, runsCommands: declared.runsCommands },
          // `NodeBudget.tokens.cap` for a graph node. Null ⇒ the global
          // per-agent default, which is what every stage ran on before.
          ...(companionStageCap!==undefined?{maxTokenBudget:companionStageCap}:node.maxTokens != null ? { maxTokenBudget: node.maxTokens } : {}),
          // Charged cumulatively: a retry inside the worker, and every later
          // visit of this node, add to the same total.
          onTokens: (t) => { spentTokens += t; },
          ...(this.grantedToolIds(declared) ? { extraToolIds: this.grantedToolIds(declared) } : {}),
          swarmParent: {
            signal: this.signals.get(pipeline.id),
            id: args.rootAgentId,
            rootSessionId: sessionId,
            topicPath: node.visits > 1
              ? `pipeline/${pipeline.id}/${node.name}#visit${node.visits}`
              : `pipeline/${pipeline.id}/${node.name}`,
            subtopic: node.visits > 1 ? `${node.name} (visit ${node.visits})` : node.name,
          },
          onCounters: (c) => { counters = c; },
          onWorkerSpawned: (id) => { workerIds.add(id); },
          onPartialOutput: (text) => { partialText = text; savePartial(text); },
          ...(declared.skillIds?.length ? { skillIds: declared.skillIds } : {}),
          ...(declared.autoSkills ? { decideSkills: true } : {}),
          onSkills: ({ declared: fixed, decided }) => {
            const parts = [
              ...fixed.map((skill) => skill.name),
              ...decided.map((skill) => `${skill.name} (picked by the decision model, ${Math.round(skill.p * 100)}%)`),
            ];
            coreLogger.info({ pipelineId: pipeline.id, stage: node.name, declared: fixed.map((s) => s.id), decided }, 'Stage skills loaded in full');
            messageRepository.create({
              sessionId,
              role: 'system',
              content: `**${node.name}** loaded skill${parts.length === 1 ? '' : 's'}: ${parts.join(', ')}`,
              metadata: { ...identity, pipelineId: pipeline.id, stageId: node.id, pipelineEvent: 'stage_skills' },
            }).catch((err: unknown) => coreLogger.error({ err }, 'background task failed in pipeline-manager'));
          },
        },
      ));

      // Worker failures must never become a successful "[object Object]" handoff.
      if ((result != null && typeof result !== 'string') || result === '[object Object]') {
        const detail = result && typeof result === 'object' && 'error' in result && typeof result.error === 'string'
          ? result.error.slice(0, 2000) : 'The worker returned an invalid value instead of a text report.';
        throw new Error(`Stage "${node.name}" did not return a text report. ${detail}`);
      }
      stageReport = result ?? '';
      // A node that returns nothing has not reported, whatever its status.
      if (String(result ?? '').trim() === '') {
        throw new Error(
          `Stage "${node.name}" returned an empty result. The worker ended without producing ` +
            `any output (commonly a truncated turn or an exhausted budget), so there is nothing ` +
            `to hand to the next stage.`,
        );
      }

      if (['paused', 'stopped'].includes((await this.getPipeline(pipeline.id))?.status ?? '')) {
        await this.updateNode(node.id, { status: 'pending' });
        return { output: '', raw: '', stopped: { pipelineId: pipeline.id, result: 'Pipeline stopped; resume from the saved stage checkpoint.' } };
      }
      const uncertainIds = (counters as SideEffectCounters | null)?.uncertainActionIds;
      if (uncertainIds?.length) {
        return { output: '', raw: '', stopped: await this.pauseForCoordinator(pipeline, node, `Stage ran commands/actions whose outcomes are uncertain. Inspect and resolve recovery records before retrying: ${uncertainIds.join(', ')}. Stage report: ${stageReport.slice(-2000)}`, attemptId, itemId, 'Inspect uncertain actions and their external effects, resolve the named records through resolve_tool_action, then resume the saved stage.') };
      }
      const handoff = parseStructuredHandoff(String(result));
      const policyRepair = stagePolicyRepairReason(handoff, counters);
      if (policyRepair) {
        await this.updateNode(node.id, { output: stripPipelineControlBlocks(stageReport) });
        return { output: '', raw: '', stopped: await this.pauseForCoordinator(pipeline, node,
          `Policy enforcement requires repair: ${policyRepair}`, attemptId, itemId,
          'Inspect the refused command and its effective permission or flow-consent binding. Apply an existing concrete approval when available; if consent is missing, request approval for the actual tool call and persist its scope. Do not redispatch unchanged work or ask the same generic user-decision question. Resume only after the required command is authorized.') };
      }
      if (handoff?.deferredUntil && Date.parse(handoff.deferredUntil) > Date.now()) {
        const current = await this.getPipeline(pipeline.id);
        const summary = `Item ${itemId ?? '(stage)'} deferred until ${handoff.deferredUntil}: ${handoff.deferredReason}`;
        await this.updateNode(node.id, { status: 'pending', output: stripPipelineControlBlocks(stageReport) });
        await this.updatePipeline(pipeline.id, { status: 'paused', summary, metadata: { ...current?.metadata, resumeAfter: handoff.deferredUntil, deferredItemId: itemId, deferredReason: handoff.deferredReason } });
        return { output: '', raw: '', stopped: { pipelineId: pipeline.id, result: summary } };
      }
      const verdict = declared.stageType === 'qa_validation' ? this.parseQAResult(String(result)) : null;
      const itemsForDecision = handoff ? await pipelineRepository.getPlanItems(pipeline.id) : [];
      const referenced = handoff?.openQuestions.find(question => /user|decision|approval|rule|blocked/i.test(question)
        && itemsForDecision.some(item => item.id !== itemId && !['done', 'skipped'].includes(item.status)
          && (question.includes(item.id) || question.includes(item.id.slice(0, 8))) && /decision|user|approval|rule/i.test(item.title + ' ' + (item.detail ?? ''))));
      const pendingDecision = handoff?.blockedOnDecision ?? (referenced ? {
        itemId: itemsForDecision.find(item => item.id !== itemId && !['done', 'skipped'].includes(item.status)
          && /decision|user|approval|rule/i.test(item.title + ' ' + (item.detail ?? ''))
          && (referenced.includes(item.id) || referenced.includes(item.id.slice(0, 8))))!.id, question: referenced,
      } : undefined);
      if (pendingDecision) {
        const matches = itemsForDecision.filter(item => item.id === pendingDecision.itemId || item.id.startsWith(pendingDecision.itemId));
        const decisionItem = matches.length === 1 ? matches[0] : undefined;
        if (!decisionItem || ['done', 'skipped'].includes(decisionItem.status)) {
          return { output: '', raw: '', stopped: await this.pauseForCoordinator(pipeline, node, `Decision reference is unavailable or already settled: ${pendingDecision.itemId}. Inspect the existing decision instead of retrying implementation.`, attemptId, itemId) };
        }
        const current = await this.getPipeline(pipeline.id);
        await this.updateNode(node.id, { status: 'pending', output: stripPipelineControlBlocks(stageReport) });
        await this.updatePipeline(pipeline.id, { metadata: { ...current?.metadata, pendingDecision: {
          ...pendingDecision, itemId: decisionItem.id, blockedItemId: itemId, nodeKey: node.nodeKey, attemptId, report: stageReport,
        } } });
        const answer = await this.requestPipelineApproval(pipeline, node, rootAgent,
          `User decision required before this item can proceed: ${decisionItem.title}`,
          pendingDecision.question, context, pendingDecision.options, 'question') as { approved?: boolean; response?: string; decidedBy?: string; decidedAt?: string };
        if (!answer.approved || !answer.response?.trim() || /^(pause|cancel|defer|not now)$/i.test(answer.response.trim()) || (!pendingDecision.options?.length && /^approved?$/i.test(answer.response.trim()))) {
          await this.updatePipeline(pipeline.id, { status: 'paused', summary: `Blocked on user decision ${decisionItem.id}: ${pendingDecision.question}` });
          return { output: '', raw: '', stopped: { pipelineId: pipeline.id, result: 'Pipeline paused for a real user decision; no file-change contract or item retry was consumed.' } };
        }
        const decision = { itemId: decisionItem.id, blockedItemId: itemId, nodeKey: node.nodeKey, attemptId, question: pendingDecision.question, response: answer.response,
          decidedBy: answer.decidedBy ?? pipeline.userId, decidedAt: answer.decidedAt ?? new Date().toISOString() };
        if (!await pipelineRepository.settleUserDecision(pipeline.id, decision)) {
          return { output: '', raw: '', stopped: { pipelineId: pipeline.id, result: 'Decision was not applied: the pipeline was paused/stopped or the pending decision changed. Inspect status before resuming.' } };
        }
        return this.runStepNode({ ...args, partial: undefined,
          declared: declared.producesArtifacts ? { ...declared, producesArtifacts: false, runsCommands: true } : declared,
          input: `${input}\n\nRECORDED USER DECISION: ${JSON.stringify(decision)}\nUse this decision for the required work. Verification-only work is valid for this approved decision: do not manufacture file changes. Run the previously blocked required gate once and report evidence; do not relax acceptance criteria.`, startReason: 'user_decision' });
      }
      const policyRefusals = (counters as SideEffectCounters | null)?.policyRefusals;
      if ((handoff?.stopped || handoff?.environmentBlocked) && policyRefusals?.length) {
        throw new StageContractError(`Stage "${node.name}" stopped: blocked by Octipus policy: ${policyRefusals.join('; ')}. The refused command was not executed. Choose a permitted way to complete the required checks; never bypass the policy.`);
      }
      const environment = handoff?.environmentBlocked || ((handoff?.stopped || verdict?.passed === false)
        ? stageEnvironmentReason(verdict ? [...verdict.issues, verdict.feedback].join('\n') : String(result)) : undefined);
      if (environment && recheck?.nodeKey === node.nodeKey && (recheck.itemId ?? null) === itemId
        && !((counters as SideEffectCounters | null)?.commandsRun)) {
        if (!args.environmentRecheckCorrection) return this.runStepNode({ ...args, partial: undefined,
          environmentRecheckCorrection: true, startReason: 'environment_recheck_correction',
          input: `${args.input}\n\nThe environment recheck produced no new command execution. Do not reuse the historical failure. Run the required gate now and report its new result; do not change product files to satisfy this check.` });
        const current = await this.getPipeline(pipeline.id);
        const { environmentBlock: previousBlock, ...metadata } = current?.metadata ?? {};
        await this.updatePipeline(pipeline.id, { metadata: { ...metadata, lastEnvironmentBlock: previousBlock } });
        return { output: '', raw: '', stopped: await this.pauseForCoordinator(pipeline, node,
          'The environment recheck did not execute the required command. The old error is historical; current environment status is unverified.', attemptId, itemId,
          'Check this stage\'s available execution tool. Resume for a fresh required-gate execution; do not classify the old log as a new environment failure.') };
      }
      if (environment) throw new StageEnvironmentError(environment);
      await this.assertStageEvidence({
        sessionId,
        pipelineId: pipeline.id,
        stageName: node.name,
        checkScope: `${itemId ? `item:${itemId}` : 'run'}:node:${node.nodeKey}`,
        declared,
        before,
        workspaceRoot,
        context,
        counters,
        onObserved: args.onObserved,
      });

      // A planner that produced no plan would send the loop straight past every
      // item — zero iterations reading as success. Same shape as the artifacts
      // gate: a declaration is a contract, not a hint.
      if (declared.producesPlan) {
        const items = await pipelineRepository.getPlanItems(pipeline.id);
        if (items.length === 0) {
          throw new StageContractError(
            `Stage "${node.name}" declares producesPlan but left no plan items. ` +
              `It must call \`plan__add_items\` with the steps the pipeline should carry out.`,
          );
        }
      }

      // A stage that says it stopped short delivered nothing, whatever its
      // status (#16). Retried like any contract failure: this stage, this item.
      if (parseStructuredHandoff(String(result))?.stopped) {
        throw new StageContractError(
          `Stage "${node.name}" reported that it stopped before finishing its work. A failed probe ` +
            `of your own (a guessed path, a missing helper binary, an exploratory command's exit code) ` +
            `is not a reason to stop: find the real path, use an available alternative, and finish the stage.`,
        );
      }

      // Persist and forward the STRIPPED reply, so the internal block is never
      // shown or bled into the next node — but RETURN the raw one as well, so
      // the handoff can still be parsed from it. Returning only the stripped
      // reply is what killed the structured path: `createHandoffContext` was
      // handed text the block had already been cut out of, so
      // `parseStructuredHandoff` returned null every time and every stage fell
      // back to scraping prose with regexes, while the prompt kept asking each
      // one for a fence nothing read.
      const raw = String(result || '');
      const providerState = await this.getPipeline(pipeline.id);
      const providers = providerState?.metadata?.stageProviders as Record<string, Record<string, unknown>> ?? {};
      await this.updatePipeline(pipeline.id, { metadata: { ...providerState?.metadata,
        stageProviders: { ...providers, [node.nodeKey]: { ...providers[node.nodeKey], quota: 'available' } } } });
      const output = stripPipelineControlBlocks(raw);

      const completedRun = await this.getPipeline(pipeline.id);
      const block = completedRun?.metadata?.environmentBlock as { nodeKey?: string; itemId?: string | null; attemptId?: string } | undefined;
      const coordinator = completedRun?.metadata?.coordinatorRequest as { nodeKey?: string } | undefined;
      const resolvedBlock = block?.nodeKey === node.nodeKey && (block.itemId ?? null) === itemId && block.attemptId === attemptId;
      if (resolvedBlock || coordinator?.nodeKey === node.nodeKey) {
        const metadata = { ...completedRun?.metadata };
        if (resolvedBlock) delete metadata.environmentBlock;
        if (coordinator?.nodeKey === node.nodeKey) delete metadata.coordinatorRequest;
        await this.updatePipeline(pipeline.id, { metadata });
      }
      await this.updateNode(node.id, { status: 'completed', output, completedAt: new Date() });
      // Finished: the attempt's progress is superseded by its output.
      if (partialText) savePartial(null);
      await partialWrite;
      recordRunEvent({
        runId: sessionId,
        subject: 'pipeline_node',
        subjectId: node.nodeKey,
        event: 'node_completed',
        payload: { pipelineId: pipeline.id, name: node.name, visit: node.visits, ...identity, output: output.slice(-20000), outputChars: output.length, ...(declared.stageType === 'qa_validation' ? { verdict: this.parseQAResult(raw) } : {}) },
      });

      const stageSummary = output.length > 300
        ? `${output.slice(0, 300).replace(/\n/g, ' ').trim()}...`
        : output.replace(/\n/g, ' ').trim();

      rootAgent['emit']({
        type: 'pipeline_event',
        userId: pipeline.userId,
        sessionId,
        data: {
          ...identity,
          event: 'stage_completed',
          pipelineId: pipeline.id,
          stageId: node.id,
          name: node.name,
          role: node.role,
          summary: stageSummary.slice(0, 200),
        },
        timestamp: new Date(),
      });

      messageRepository.create({
        sessionId,
        role: 'system',
        content: `**${node.name}** (${node.role || 'agent'}) completed: ${stageSummary.slice(0, 200)}`,
        metadata: { pipelineId: pipeline.id, stageId: node.id, pipelineEvent: 'stage_completed' },
      }).catch((err: unknown) => coreLogger.error({ err }, 'background task failed in pipeline-manager'));

      return { output, raw };
    } catch (error) {
      if((error as Error)?.name==='CompanionBudgetWaitError'){
        const message=(error as Error).message;await this.updateNode(node.id,{status:'pending'});await this.updatePipeline(pipeline.id,{status:'paused',summary:message},{runWide:true});
        return {output:'',raw:'',stopped:{pipelineId:pipeline.id,result:message}};
      }
      // The stage's own reason, without worker-spawner's `Worker "x" failed:` wrapper (#7).
      const errorMsg = (error as Error).message.replace(/^Worker "[^"]*" failed: /, '');
      await partialWrite;
      if (this.signals.get(pipeline.id)?.aborted && (await this.getPipeline(pipeline.id))?.status !== 'failed') {
        await this.updatePipeline(pipeline.id, { status: 'stopped', summary: 'Pipeline stopped; resume from the saved stage checkpoint.' });
      }
      if (['paused', 'stopped'].includes((await this.getPipeline(pipeline.id))?.status ?? '')) {
        await this.updateNode(node.id, { status: 'pending' });
        return { output: '', raw: '', stopped: { pipelineId: pipeline.id, result: 'Pipeline stopped; resume from the saved stage checkpoint.' } };
      }
      if (error instanceof StageReadOnlyViolation) {
        const current = await this.getPipeline(pipeline.id);
        await this.updateNode(node.id, { status: 'pending', output: stripPipelineControlBlocks(stageReport), error: errorMsg });
        await this.updatePipeline(pipeline.id, { status: 'paused', summary: `Read-only write flagged at "${node.name}". Its report/verdict was retained for coordinator inspection; the item was not failed. ${errorMsg}`,
          metadata: { ...current?.metadata, readOnlyViolation: { nodeKey: node.nodeKey, attemptId, itemId, reason: errorMsg, report: stageReport, verdict: this.parseQAResult(stageReport) } } });
        return { output: '', raw: '', stopped: { pipelineId: pipeline.id, result: 'Read-only write flagged; verdict retained. Coordinator must inspect the write before resuming verification.' } };
      }
      if (/Tool is not available to this agent/i.test(errorMsg) || /update_work_plan|get_work_plan/i.test(errorMsg) && /not available|environment blocked/i.test(errorMsg)) {
        return { output: '', raw: '', stopped: await this.pauseForCoordinator(pipeline, node, errorMsg, attemptId, itemId) };
      }
      if (error instanceof StageEnvironmentError || stageEnvironmentReason(errorMsg)) {
        const current = await this.getPipeline(pipeline.id);
        const corrections = (current?.metadata?.environmentCorrections ?? {}) as Record<string, number>;
        if (!corrections[attemptId]) {
          await this.updatePipeline(pipeline.id, { metadata: { ...current?.metadata, environmentCorrections: { ...corrections, [attemptId]: 1 } } });
          return this.runStepNode({ ...args, partial: undefined,
            input: `${input}\n\nENVIRONMENT REPORT NEEDS CORRECTION (one retry of this stage, not the item): ${errorMsg}\nA failed ad-hoc probe is not an environment blocker. Check the correct workspace package cwd and use its installed dependencies (zod may only resolve in packages/shared; tsx may be absent). Use available tools; coordinator-only plan tools are not yours. Run the required contract gates. Report environmentBlocked only if a required gate or a declared toolchain/service is still unavailable; include the exact required command and error. Do not fabricate file changes. Respect run invariants: do not rerun a benchmark without a relevant change or newly recorded rule; report blockedOnDecision when a real user choice is pending.`, startReason: 'environment_probe_correction' });
        }
        return { output: '', raw: '', stopped: await this.pauseForEnvironment(pipeline, node, errorMsg, attemptId, itemId) };
      }
      if (isApprovalWaitEnded(errorMsg)) return this.awaitStageApproval(args, { since: stageStartedAt, reason: errorMsg, workerIds, partialText });
      // The stage's role is gone (an operator deleted it, its plugin package
      // was disabled or uninstalled). Paused, not failed and never run as
      // another role: re-enabling the package and resuming picks up here.
      if (error instanceof UnknownRoleError) {
        await this.updateNode(node.id, { status: 'pending', error: errorMsg });
        await this.updatePipeline(pipeline.id, { status: 'paused', summary: `Paused at "${node.name}": ${errorMsg}` });
        return { output: '', raw: '', stopped: { pipelineId: pipeline.id, result: errorMsg } };
      }
      if (error instanceof WorkerInterruptedError) {
        const current = await this.getPipeline(pipeline.id);
        await this.updateNode(node.id, { status: 'pending', error: errorMsg });
        await this.updatePipeline(pipeline.id, { status: 'paused', summary: errorMsg,
          metadata: { ...current?.metadata, interruption: { ...error.interruption, checkpoint: { nodeKey: node.nodeKey, attemptId, itemId } } } });
        return { output: '', raw: '', stopped: { pipelineId: pipeline.id, result: errorMsg } };
      }
      if (classifyError(error).reason === FailoverReason.QUOTA_EXHAUSTED) {
        const current = await this.getPipeline(pipeline.id);
        const resetsAt = providerResetAt(errorMsg)?.toISOString();
        await this.updateNode(node.id, { status: 'pending', error: errorMsg });
        await this.updatePipeline(pipeline.id, { status: 'paused', summary: `Provider quota unavailable at "${node.name}". Configure its topic Backup model or wait for reset, then resume this saved attempt. ${errorMsg}`,
          metadata: { ...current?.metadata, providerBlock: { nodeKey: node.nodeKey, attemptId, resetsAt, error: errorMsg },
            stageProviders: { ...(current?.metadata?.stageProviders as Record<string, unknown> ?? {}), [node.nodeKey]: {
              ...((current?.metadata?.stageProviders as Record<string, Record<string, unknown>> | undefined)?.[node.nodeKey]), quota: 'exhausted', resetsAt, error: errorMsg } } } });
        const promptKey = `${node.nodeKey}:${attemptId}:${resetsAt ?? errorMsg}`;
        if (context.attended !== false && current?.metadata?.quotaPrompted !== promptKey) {
          const blocked = await this.getPipeline(pipeline.id);
          await this.updatePipeline(pipeline.id, { metadata: { ...blocked?.metadata, quotaPrompted: promptKey } });
          const answer = await this.requestPipelineApproval(pipeline, node, rootAgent,
            `Provider quota exhausted at "${node.name}". ${resetsAt ? `Reported reset: ${resetsAt}.` : errorMsg} Configured alternatives did not complete the stage.`,
            'Configure an alternate model in this topic’s Backup binding, then approve to retry this saved attempt. Pause leaves all previous outputs intact.',
            context, ['Approve', 'Pause']) as { approved: boolean; response?: string };
          if (answer.approved && replyAnswer(answer.response ?? '') === 'approve') {
            await this.updatePipeline(pipeline.id, { status: 'running', summary: `Retrying "${node.name}" after provider configuration review.` });
            return this.runStepNode({ ...args, startReason: 'provider_recovery' });
          }
          await this.updatePipeline(pipeline.id, { status: 'paused', summary: `Provider quota unavailable at "${node.name}"; resume after configuring a Backup or quota reset.` });
        }
        return { output: '', raw: '', stopped: { pipelineId: pipeline.id, result: 'Pipeline paused on provider quota; prior stage outputs and this attempt checkpoint are preserved.' } };
      }
      if (error instanceof StageContractError && args.retryContract) {
        await this.updateNode(node.id, { status: 'pending', error: errorMsg });
        recordRunEvent({ runId: sessionId, subject: 'pipeline_node', subjectId: node.nodeKey,
          event: 'node_failed', payload: { pipelineId: pipeline.id, ...identity, reason: errorMsg, retry: true } });
        return { output: '', raw: '', contractFailure: errorMsg };
      }
      const remaining = (await pipelineRepository.getPlanItems(pipeline.id))
        .filter(item => item.status !== 'done' && item.status !== 'skipped')
        .map(item => item.title);
      const remainingNote = remaining.length ? ` Remaining items: ${remaining.join('; ')}.` : '';
      await this.updateNode(node.id, { status: 'failed', error: errorMsg });
      recordRunEvent({
        runId: sessionId,
        subject: 'pipeline_node',
        subjectId: node.nodeKey,
        event: 'node_failed',
        payload: { pipelineId: pipeline.id, name: node.name, visit: node.visits, ...identity, reason: errorMsg },
      });
      await this.updatePipeline(pipeline.id, {
        status: 'failed',
        summary: `Failed at stage: ${node.name} — ${errorMsg}${remainingNote}`,
      });

      coreLogger.error({ error, pipelineId: pipeline.id, stage: node.name }, 'Pipeline stage failed');
      getNotificationService().notify(
        pipeline.userId,
        'pipeline_error',
        `Pipeline "${title}" failed`,
        `Failed at stage "${node.name}": ${errorMsg}`,
        { pipelineId: pipeline.id, stage: node.name },
      ).catch((err: unknown) => coreLogger.error({ err }, 'background task failed in pipeline-manager'));

      return { output: '', raw: '', stopped: { pipelineId: pipeline.id, result: `Pipeline failed at "${node.name}": ${errorMsg}${remainingNote}` } };
    } finally {
      if(companionStageCap!==undefined)await (await import('@/core/companion/scheduling')).releaseCompanionStage(pipeline.id);
      // Charge the node whatever this visit cost, success or failure — a run
      // that failed still burned the tokens, and the pool it draws from is what
      // bounds a loop whose item count is not known when the run starts. The
      // in-memory row is updated too: the walker sums it without re-reading.
      if (spentTokens > 0) {
        // Atomic: parallel lanes charge the same node row and the same run metadata.
        if (itemId) await pipelineRepository.addItemTokens(pipeline.id, itemId, spentTokens);
        node.tokensUsed = await pipelineRepository.addNodeTokens(node.id, spentTokens);
        recordRunEvent({
          runId: sessionId,
          subject: 'pipeline_node',
          subjectId: node.nodeKey,
          event: 'node_tokens',
          payload: {
            pipelineId: pipeline.id,
            name: node.name,
            visit: node.visits,
            tokens: spentTokens,
            attemptId, itemId,
            cumulative: node.tokensUsed,
            cap: node.maxTokens ?? null,
          },
        });
      }
    }
  }

  /** Pipeline metadata recording `gates` as approved, after the user approved a prompt naming them. */
  private async approveGates(pipelineId: string, gates: PipelineGate[]): Promise<{ metadata?: Record<string, unknown> }> {
    return gates.length
      ? { metadata: withApprovedCalls((await this.getPipeline(pipelineId))?.metadata, gates.flatMap(gate => gateCommandCalls(gate.command, gate.nodeKey, gate.hostServices))) }
      : {};
  }

  /**
   * A worker gave up waiting on a human approval (#12/#20). Nobody said no, so
   * this is never a failure: the stage parks as `awaiting_approval`, the call it
   * was blocked on is raised again as a durable request (prompt, push, and
   * `get_pipeline_status`), and the stage re-runs once the user approves — the
   * same call then executes without asking, in this stage attempt only
   * (`approved-calls.ts`). A denial or a stop pauses the run at this stage.
   *
   * The blocked call is the request the worker named when it gave up
   * (`approvalWaitReason`), and only when that request is this attempt's own:
   * raised by a worker this attempt spawned, in this pipeline's session, since
   * the attempt started. Anything else is not guessed at: the stage parks on a
   * plain "continue the stage" question and grants nothing.
   */
  private async awaitStageApproval(
    args: Parameters<PipelineManager['runStepNode']>[0],
    blocked: { since: Date; reason: string; workerIds: Set<string>; partialText: string },
  ): Promise<Awaited<ReturnType<PipelineManager['runStepNode']>>> {
    const { pipeline, node, attemptId } = args;
    const { reason } = blocked;
    const agentId = `pipeline:${pipeline.id}`;
    const hostServices = args.declared.hostServices === true;
    const workerRequestId = approvalWaitRequestId(reason);
    const [row] = workerRequestId
      ? await this.db.select().from(permissionRequests)
        .where(and(eq(permissionRequests.id, workerRequestId), eq(permissionRequests.sessionId, pipeline.sessionId),
          eq(permissionRequests.userId, pipeline.userId), gte(permissionRequests.createdAt, blocked.since), ne(permissionRequests.agentId, agentId)))
        .limit(1)
      : [];
    const asked = row && blocked.workerIds.has(row.agentId) && ['pending', 'expired'].includes(row.status) ? row : undefined;
    if (workerRequestId && !asked) {
      coreLogger.warn({ pipelineId: pipeline.id, stage: node.name, workerRequestId }, 'Blocked request is not this stage attempt\'s own; parking without a grant');
    }
    const toolArgs = (asked?.context?.toolArguments ?? {}) as Record<string, unknown>;
    // The prompt shows the row's label; the grant needs the name the call routes under.
    const toolName = asked ? routedToolName(asked.toolId, asked.action, asked.context?.toolName) : undefined;
    const item = args.itemId ? (await pipelineRepository.getPlanItems(pipeline.id)).find(i => i.id === args.itemId) : undefined;
    const signal = this.signals.get(pipeline.id);
    const permissions = getPermissionManager();
    const approvalFlowConsent = flowConsentOf(pipeline.sessionId);
    // From a lane: one prompt on the run at a time, and only this lane waits.
    const turn = await this.laneApprovalTurn(pipeline.id, async () => {
    const requestId = await permissions.requestApproval(pipeline.userId, agentId, asked?.toolId ?? 'pipeline',
      asked?.action ?? 'resume_stage', toolArgs, pipeline.sessionId,
      `Pipeline stage "${node.name}": ${asked?.context?.toolName ?? 'continue'}`, signal, pipeline.workspaceId);
    const pendingApproval: PendingStageApproval = {
      requestId, workerRequestId: asked?.id ?? null, stage: node.name, nodeKey: node.nodeKey, attemptId,
      fingerprint: asked && toolName ? callFingerprint(asked.toolId, asked.action, toolName, toolArgs) : null, hostServices, flowConsent: approvalFlowConsent,
      itemId: item?.id ?? null, item: item?.title ?? null,
      toolId: asked?.toolId ?? null, action: asked?.action ?? null, toolName: toolName ?? null,
      subject: approvalSubject(toolArgs) ?? null, reason,
    };
    await this.updateNode(node.id, { status: 'awaiting_approval', error: reason });
    await this.updatePipeline(pipeline.id, {
      status: 'awaiting_approval',
      summary: `Waiting for approval at "${node.name}": ${pendingApproval.subject ?? pendingApproval.toolName ?? 'continue the stage'}.`,
      metadata: { ...((await this.getPipeline(pipeline.id))?.metadata ?? {}), pendingApproval },
    });
    const approved = await permissions.waitForApproval(requestId, { agentId, signal });
    const [decision] = await this.db.select().from(permissionRequests).where(eq(permissionRequests.id, requestId)).limit(1);
    recordRunEvent({ runId: pipeline.sessionId, subject: 'pipeline_node', subjectId: node.nodeKey, event: 'result',
      payload: { pipelineId: pipeline.id, kind: 'approval', attemptId, itemId: args.itemId, requestId,
        command: pendingApproval.subject, decision: decision?.status ?? 'unknown', decidedBy: decision?.resolvedBy ?? null,
        decidedAt: decision?.resolvedAt ?? null } });
    const current = await this.getPipeline(pipeline.id);
    const { pendingApproval: _answered, ...metadata } = (current?.metadata ?? {}) as Record<string, unknown>;
    if (approved && current?.status === 'awaiting_approval') {
      const call = asked && asked.toolId !== 'action_recovery' ? approvedCallOf({ toolId: asked.toolId, toolName, action: asked.action, args: toolArgs }, { nodeKey: node.nodeKey, attemptId, hostServices }, pendingApproval.flowConsent) : undefined;
      await this.updatePipeline(pipeline.id, { status: 'running', summary: `Approval granted at "${node.name}"; continuing the stage.`, metadata: call ? withApprovedCalls(metadata, [call]) : metadata });
      return { granted: true as const, subject: pendingApproval.subject };
    }
    await this.updateNode(node.id, { status: 'pending' });
    await this.updatePipeline(pipeline.id, current && ['paused', 'stopped'].includes(current.status) ? { metadata } : {
      status: 'paused', metadata,
      summary: `Approval at "${node.name}" was not granted. Resume to re-run this stage.`,
    });
    return { granted: false as const, subject: pendingApproval.subject };
    });
    if (turn.granted) {
      // Same attempt, same `resumeKey`: a resumable CLI continues the conversation
      // it stopped in (#20); a cold one gets what it had said so far.
      const partial = blocked.partialText
        ? { attemptId, itemId: args.itemId, text: blocked.partialText, at: new Date().toISOString() }
        : args.partial;
      return this.runStepNode({ ...args, partial, startReason: 'approval_resume', input: `${approvedResumeNote(turn.subject)}\n\n${args.input}` });
    }
    return { output: '', raw: '', stopped: { pipelineId: pipeline.id, result: `Pipeline paused at "${node.name}": the approval was not granted. Resume to re-run this stage.` } };
  }

  /**
   * Run the plan's pending items in parallel lanes (`pipeline-lanes.ts`): each
   * item walks the whole loop body in its own git worktree through this same
   * walker (`walk` with `lane`), so every gate of the serial path — stage
   * approvals, QA retries and their escalation, evidence, contracts — applies
   * unchanged, and whatever would pause or fail the run stops only that lane.
   */
  private async runItemLanes(a: {
    walkArgs: Parameters<PipelineManager['walk']>[0];
    context: AgentContext;
    head: string;
    previousOutput: string;
    handoffChain: HandoffContext[];
    gates: PipelineGate[];
    workspaceRoot: string | null;
  }): Promise<{ stopped?: { pipelineId: string; result: string } }> {
    const { pipeline, graph } = a.walkArgs;
    const pause = async (summary: string) => {
      await this.updatePipeline(pipeline.id, { status: 'paused', summary });
      return { stopped: { pipelineId: pipeline.id, result: summary } };
    };
    // Re-read: the run's repository can be set while it runs (update_pipeline_items repoPath, known issue #32).
    const root = runRepoPath((await this.getPipeline(pipeline.id))?.metadata) ?? a.workspaceRoot;
    const repo = root ? await gitTopLevelOf(root) : null;
    if (!repo) {
      return pause('Parallel plan items run each item in its own git worktree, so the run needs a git repository root. ' +
        'Set the run\'s repoPath (update_pipeline_items) or set maxParallelItems to 1, then resume.');
    }
    const firstBody = graph.edges.find(edge => edge.from === a.head && edge.condition === 'loop_body')?.to;
    if (!firstBody) throw new Error(`Loop "${a.head}" has no body to run in lanes.`);
    // Resuming the run resumes its blocked lanes too, each from its saved stage.
    for (const row of await pipelineRepository.getPlanItems(pipeline.id)) {
      if (row.lane?.state === 'blocked' && row.status !== 'skipped') await pipelineRepository.updatePlanItem(row.id, { lane: { ...row.lane, resumeRequested: true } });
    }
    const bodyKeys = new Set(graph.nodes.filter(node => node.parentKey === a.head).map(node => node.key));
    // Post-merge gates: the loop body's verify commands, on the merged run branch.
    const postMergeGates = a.gates.filter(gate => bodyKeys.has(gate.nodeKey));
    const handle = (worktree: LaneWorktree) => ({ id: worktree.id, repoRoot: worktree.repoRoot, path: worktree.path, branch: worktree.branch, baseSha: worktree.baseSha });
    const toLane = (row: PlanItemRow): LaneItem => ({ id: row.id, ordinal: row.ordinal, title: row.title, status: row.status,
      dependsOn: row.dependsOn ?? [], touches: row.touches ?? null, parallel: row.parallel === 'serial' ? 'serial' : 'auto', lane: row.lane ?? null });
    // A pause no lane body has consumed yet (e.g. every lane queued on the merge lane) pauses the run here.
    const halted = async () => {
      if (this.signals.get(pipeline.id)?.aborted) return true;
      const current = await this.getPipeline(pipeline.id);
      if (!current || ['paused', 'stopped', 'failed'].includes(current.status)) return true;
      return this.pauseRequested(pipeline.id, true);
    };
    const record = (event: string, payload: Record<string, unknown>) => recordRunEvent({ runId: pipeline.sessionId, subject: 'plan_item',
      subjectId: String(payload.itemId ?? pipeline.id), event: 'lane', payload: { pipelineId: pipeline.id, decision: event, ...payload } });
    const heavyGate = heavyGateFor(pipeline.id);
    /** Kill the lane's processes and remove its labelled containers; what went is in the run log. */
    const teardown = async (item: Pick<LaneItem, 'id' | 'title'>, worktree: LaneWorktree | undefined, at: string) => {
      const removed = await teardownLane({ itemId: item.id, worktreePath: worktree?.path });
      if (removedAnything(removed)) record('lane_teardown', { itemId: item.id, title: item.title, at, ...removed });
    };

    let result: LanesResult;
    try {
      result = await runLanes({
        heavyGate,
        loadItems: async () => (await pipelineRepository.getPlanItems(pipeline.id)).map(toLane),
        limits: async () => {
          const current = await this.getPipeline(pipeline.id);
          const items = await pipelineRepository.getPlanItems(pipeline.id);
          const budget = pipelineBudget(current ?? pipeline, await pipelineRepository.getNodes(pipeline.id), items, getConfig().agent.pipelineTokenBudget);
          const done = items.filter(item => item.status === 'done' && typeof budget.byItem[item.id] === 'number');
          return {
            maxParallelItems: current?.maxParallelItems ?? 1,
            freeAgentSlots: getAgentManager().freeLaneSlots(),
            budget: { pool: budget.pool, spent: budget.spent, spentByItem: budget.byItem,
              perItem: done.length ? Math.ceil(done.reduce((sum, item) => sum + budget.byItem[item.id], 0) / done.length) : null },
          };
        },
        runHalted: halted,
        projectHead: async () => {
          const head = await headOf(repo);
          if (!head) throw new Error(`Repository ${repo} has no commit to start lanes from.`);
          return head;
        },
        projectBranch: async () => {
          const branch = await branchOf(repo);
          if (!branch) throw new Error(`Repository ${repo} is not on a branch; lanes merge only into a branch.`);
          return branch;
        },
        createWorktree: async (item, baseSha) => {
          const created = await createWorktree(repo, `lane-${item.id.slice(0, 8)}-${randomUUID().slice(0, 8)}`,
            { baseRef: baseSha, linkNodeModules: getConfig().swarm.worktreeLinkNodeModules !== false });
          return { id: created.id, path: created.path, branch: created.branch, baseSha: created.baseSha, repoRoot: created.repoRoot };
        },
        adoptWorktree: async worktree => adoptWorktree(worktree.id, worktree.path),
        runBody: async (item, laneState, saveProgress) => {
          // Each stage boundary ends the previous stage: what it left running goes.
          const progress: typeof saveProgress = async patch => {
            if (patch.stage !== undefined) await teardown(item, laneState.worktree, `before stage ${patch.stage}`);
            await saveProgress(patch);
          };
          const scope: LaneScope = { pipelineId: pipeline.id, itemId: item.id, worktree: laneState.worktree!, holdsApproval: false, progress };
          const saved = laneState.walk ? hydrateWalk(laneState.walk) : null;
          const evidence = laneState.evidence && !saved
            ? `\n\nMERGE FEEDBACK: this item's earlier pass passed QA but could not join the run branch. ${laneState.evidence}\nFix it on top of the current run branch (already brought into your worktree).`
            : '';
          const start: WalkState = saved ?? { cursor: firstBody, previousOutput: `${a.previousOutput}${evidence}`, handoffChain: a.handoffChain,
            pipelineSources: [], traversals: {}, loopMarks: {}, pendingFeedback: {}, judgedContext: {}, currentItemId: item.id, steps: 0 };
          const walked = await laneScope.run(scope, () => this.walk({ ...a.walkArgs, context: a.walkArgs.context, resumeState: start, lane: scope }));
          if (await halted()) return { kind: 'stopped' } satisfies BodyOutcome;
          if (scope.passed) return { kind: 'passed', output: scope.passed.output };
          return { kind: 'blocked', reason: scope.block ?? walked.result };
        },
        merge: async (item, worktree) => {
          // Refuses when the lane left its branch; the merge then checks the run branch holds this commit.
          const captured = await commitWorktree(worktree, `octipus: plan item "${item.title.slice(0, 200)}"`);
          const merged = await mergeWorktree(handle(worktree), captured);
          if (merged.outcome === 'merged' || merged.outcome === 'no_changes') {
            const head = await headOf(repo);
            if (!head) throw new Error(`Repository ${repo} lost its HEAD after a merge.`);
            return { ok: true, head };
          }
          if (merged.outcome === 'conflict') return { ok: false, conflict: true, detail: merged.detail ?? 'merge conflict' };
          // Dirty project, detached HEAD, moved branch: not this item's fault; only its lane waits.
          throw new Error(`Could not merge "${item.title}" into the run branch (${merged.outcome}): ${merged.detail ?? ''}`);
        },
        syncWorktree: (worktree, greenSha) => mergeBaseIntoWorktree(worktree, greenSha),
        postMergeGates: async () => {
          // R4: the loop body's verify commands are the required gates. They run
          // on the merged run branch after EVERY merge, so the branch only moves
          // past a green tree. The final-deliverable checks (evidence hooks and
          // the auditor) run once on the merged tree after the loop
          // (`evidenceState = 'stale'` below the lanes).
          if (!postMergeGates.length) return { ok: true, detail: 'no gates declared' };
          for (const gate of postMergeGates) {
            const stage = a.walkArgs.built[graph.nodes.find(node => node.key === gate.nodeKey)!.templateIndex];
            const out = await runStageVerifyCommand(gate.command, { userId: a.context.userId, sessionId: pipeline.sessionId,
              workspaceId: a.context.workspaceId, space: a.context.space, role: stage.role, toolIds: stage.toolIds, hostServices: gate.hostServices, cwd: repo });
            if (out.includes('ENVIRONMENT BLOCKED')) throw new Error(out);
            if (!/RESULT: exit 0/.test(out)) return { ok: false, detail: out.slice(0, 4000) };
          }
          return { ok: true, detail: 'green' };
        },
        rollback: (mergeHead, toSha, branch) => rollbackProject(repo, mergeHead, toSha, branch),
        removeWorktree: async (worktree, merged) => {
          // Unmerged work (a skipped item) is committed first: the directory
          // goes, the work stays reachable on the lane's branch.
          if (!merged) await commitWorktree(worktree, 'octipus: unmerged work of a skipped plan item');
          const removed = await removeWorktree(handle(worktree), { merged });
          if (!removed.removed) coreLogger.warn({ pipelineId: pipeline.id, worktree: worktree.path, reason: removed.reason }, 'Lane worktree kept');
        },
        saveLane: async (itemId, laneState, status) => {
          await pipelineRepository.updatePlanItem(itemId, { lane: laneState, ...(status ? { status } : {}) });
        },
        finishItem: async (item, output) => {
          await pipelineRepository.updatePlanItem(item.id, { status: 'done', result: output.slice(0, 4000), completedAt: new Date() });
          recordRunEvent({ runId: pipeline.sessionId, subject: 'plan_item', subjectId: item.id, event: 'item_finished',
            payload: { pipelineId: pipeline.id, title: item.title, ordinal: item.ordinal, lane: true } });
        },
        record,
        teardown: (item, worktree) => teardown(item, worktree, item.lane?.state ?? 'stopped'),
        wake: () => new Promise(resolve => setTimeout(resolve, LANE_POLL_MS)),
      });
    } catch (err) {
      return pause(`Parallel plan items stopped: ${(err as Error).message}`);
    }
    if (result.kind === 'done') {
      releaseHeavyGate(pipeline.id);
      return {};
    }
    const current = await this.getPipeline(pipeline.id);
    if (result.kind === 'halted') {
      return { stopped: { pipelineId: pipeline.id, result: current?.summary ?? 'Pipeline paused; lanes keep their saved stage.' } };
    }
    const items = await pipelineRepository.getPlanItems(pipeline.id);
    const why = Object.entries(result.reasons).map(([id, reason]) => `"${items.find(item => item.id === id)?.title ?? id}": ${reason}`).join('; ');
    return pause(`No plan item can make progress without you: ${why}. Answer or fix the blocked item, then resume its lane ` +
      '(update_pipeline_items resumeLanes) or resume the pipeline.');
  }

  /**
   * Run one `foreach` node: close out the item just finished, then hand the
   * next PENDING one to the body.
   *
   * The plan is re-read here on every visit, which is the point of the whole
   * node kind: an item appended mid-run by a review or QA node — or by the user
   * in the UI — is picked up on the next pass instead of being deferred to a
   * follow-up pipeline.
   */
  private async runForeachNode(args: {
    pipeline: Pipeline;
    node: PipelineNodeRow;
    currentItem: PlanItemRow | null;
    lastOutput: string;
    context: AgentContext;
    title: string;
    gates: PipelineGate[];
    /** The loop's `maxPlanItems`; null ⇒ run until no item is pending. */
    maxItems: number | null;
    /** Sign the plan off without asking: nobody is watching and the step allows it. */
    autoApprove?: boolean;
    independentAutoApprove?: boolean;
    /** False when the items run in lanes: report `loop_next` without claiming an item. */
    claim?: boolean;
  }): Promise<{
    outcome: NodeOutcome;
    item: PlanItemRow | null;
    stopped?: { pipelineId: string; result: string };
  }> {
    const { pipeline, node, currentItem, lastOutput, context, title, gates, maxItems, autoApprove } = args;
    const claim = args.claim !== false;
    const rootAgent = getAgentService();

    // Skipped while it ran (`resume_pipeline` skipItems): the skip and its evidence stand.
    const closing = currentItem && (await pipelineRepository.getPlanItems(pipeline.id)).find(i => i.id === currentItem.id)?.status !== 'skipped'
      ? currentItem : null;
    if (closing) {
      await pipelineRepository.updatePlanItem(closing.id, {
        status: 'done',
        result: lastOutput.slice(0, 4000),
        completedAt: new Date(),
      });
      recordRunEvent({
        runId: pipeline.sessionId,
        subject: 'plan_item',
        subjectId: closing.id,
        event: 'item_finished',
        payload: { pipelineId: pipeline.id, title: closing.title, ordinal: closing.ordinal },
      });
    }

    if ((await this.getPipeline(pipeline.id))?.metadata?.pendingItemEdits) await pipelineRepository.applyItemEdits(pipeline.id);
    const items = await pipelineRepository.getPlanItems(pipeline.id);
    // In lanes, an item still `running` after a restart is an in-flight lane to continue.
    const pending = items.filter((i) => i.status === 'pending' || (!claim && i.status === 'running'));
    if (pending.length) {
      const current = await this.getPipeline(pipeline.id);
      const budget = pipelineBudget(current ?? pipeline, await pipelineRepository.getNodes(pipeline.id), items, getConfig().agent.pipelineTokenBudget);
      if (budget.exhausted) {
        const summary = `Pipeline token pool exhausted (${budget.spent}/${budget.pool}) after finishing the current item. Raise tokenBudget on resume_pipeline to continue with the remaining items. This is the saved pipeline run pool, separate from your daily cap. An admin can change the default agent.pipelineTokenBudget in Settings → System → Advanced configuration → Agent; changing a default does not replace this run's saved budget.`;
        await this.updatePipeline(pipeline.id, { status: 'paused', summary, metadata: { ...current?.metadata, budgetWarning: budget } });
        return { outcome: 'loop_done', item: null, stopped: { pipelineId: pipeline.id, result: summary } };
      }
      if ((budget.exhausted || budget.projectionExceedsPool) && current?.metadata?.budgetAcknowledgedPool !== budget.pool) {
        const approval = context.attended === false ? { approved: false } : await this.requestPipelineApproval(pipeline, node, rootAgent,
          `Token pool ${budget.spent}/${budget.pool} (${Math.round(budget.percent ?? 0)}%). Projected remaining cost: ${budget.projectedRemainingTokens ?? 'unknown'} tokens (${budget.projectionBasis}).`,
          'Continue with the next item? Its implementation, review and QA may exceed the pool. The run will stop before starting another item; resume_pipeline can raise tokenBudget.',
          context, ['Approve', 'Pause']) as { approved: boolean; response?: string };
        if (!approval.approved || replyAnswer((approval as { response?: string }).response ?? '') !== 'approve') {
          await this.updatePipeline(pipeline.id, { status: 'paused', summary: 'Token pool warning: paused at item boundary; raise tokenBudget on resume_pipeline.' });
          return { outcome: 'loop_done', item: null, stopped: { pipelineId: pipeline.id, result: 'Budget warning requires acknowledgement before the next item.' } };
        }
        const updated = await this.getPipeline(pipeline.id);
        await this.updatePipeline(pipeline.id, { status: 'running', metadata: { ...updated?.metadata, budgetAcknowledgedPool: budget.pool } });
      }
    }


    // An empty plan on the FIRST visit is a failure, not an empty success: the
    // template declared per-item work and nothing produced items (a template
    // whose steps declare `loopOverPlan` with no `producesPlan` step ahead of
    // them compiles fine, and would otherwise run zero iterations and report
    // "completed successfully").
    if (items.length === 0 && node.visits === 1) {
      const summary =
        `Pipeline "${title}" reached its plan loop with an empty plan. A step before the loop ` +
        `must declare producesPlan and call \`plan__add_items\`.`;
      await this.updateNode(node.id, { status: 'failed' });
      await this.updatePipeline(pipeline.id, { status: 'failed', summary });
      return {
        outcome: 'loop_done',
        item: null,
        stopped: { pipelineId: pipeline.id, result: summary },
      };
    }

    // Nobody is watching and the template allows it: the plan is approved
    // without a prompt (recorded as automatic), and the loop starts.
    if (node.requiresApproval && !node.approvedAt && autoApprove) {
      if (await this.autoApproveNode(pipeline, node, `the plan (${items.length} item${items.length === 1 ? '' : 's'})`, context, args.independentAutoApprove)) {
        node.approvedAt = new Date(); // the walker's cached row; later loop passes read it
        return this.nextPlanItem(pipeline, node, claim);
      }
    }

    // The plan needs sign-off and has none yet: show the whole list. Gated on the
    // recorded approval, not the visit count, so a resume after an unanswered or
    // rejected approval asks again instead of running every item unapproved.
    if (node.requiresApproval && !node.approvedAt) {
      await this.updateNode(node.id, { status: 'awaiting_approval' });
      // The approval helper publishes the waiting state with its request id.

      rootAgent['emit']({
        type: 'pipeline_event',
        userId: pipeline.userId,
        sessionId: pipeline.sessionId,
        data: { event: 'plan_approval_required', pipelineId: pipeline.id, stageId: node.id, items: items.length },
        timestamp: new Date(),
      });

      const list = items.map((i, n) =>
        `${n + 1}. ${i.title}${i.detail ? ` — ${i.detail}` : ''}` +
        (i.acceptance?.length ? `\n   Acceptance: ${i.acceptance.join('; ')}` : ''),
      ).join('\n');
      const approval = await this.requestPipelineApproval(pipeline, node, rootAgent,
        `Pipeline "${title}" — plan (${items.length} item${items.length === 1 ? '' : 's'}):\n\n${list}` +
          `\n\nYou can edit, reorder, or remove items on the pipeline page before approving, and ` +
          `the plan stays editable while the pipeline runs.${gateNote(gates)}`,
        `Run the plan?`,
        context,
        ['Approve', 'Stop Pipeline'],
      ) as { approved: boolean; response?: string; reason?: string };

      recordRunEvent({ runId: pipeline.sessionId, subject: 'pipeline_node', subjectId: node.nodeKey, event: 'result',
        payload: { pipelineId: pipeline.id, kind: 'gate_approval', response: approval.response ?? null,
          decidedBy: approval.response ? context.userId : null, decidedAt: new Date().toISOString(),
          decision: approval.response ? (approval.approved && approval.response !== 'Stop Pipeline' ? 'approved' : 'denied') : 'unanswered' } });
      if (!approval.approved || approval.response === 'Stop Pipeline') {
        await this.updateNode(node.id, { status: 'skipped' });
        await this.updatePipeline(pipeline.id, { status: 'paused', summary: unansweredApproval(approval)
          ? 'Nobody answered the plan approval in time. Resume the pipeline to be asked again.'
          : 'Plan rejected by user.' });
        return {
          outcome: 'loop_done',
          item: null,
          stopped: { pipelineId: pipeline.id, result: `Pipeline stopped: plan not approved.` },
        };
      }

      node.approvedAt = new Date(); // the walker's cached row; later loop passes read it
      await this.updateNode(node.id, { status: 'approved', approvedAt: node.approvedAt, approvedBy: context.userId });
      await this.updatePipeline(pipeline.id, { status: 'running', summary: `Approval granted for "${node.name}".`, ...await this.approveGates(pipeline.id, gates) });
      // Re-read: the user may have edited the plan while it sat for approval.
      return this.nextPlanItem(pipeline, node, claim);
    }

    if (pending.length === 0) {
      await this.updateNode(node.id, { status: 'completed', completedAt: new Date() });
      return { outcome: 'loop_done', item: null };
    }
    if (maxItems != null) {
      // Items this run finished. A linked work plan seeds already-done items
      // without `completedAt`, so they do not count against the cap.
      const ran = items.filter((i) => i.status === 'done' && i.completedAt).length;
      if (ran >= maxItems) {
        await this.skipOverLimit(pipeline, node, pending, maxItems);
        return { outcome: 'loop_done', item: null };
      }
    }
    return this.nextPlanItem(pipeline, node, claim);
  }

  /**
   * The loop reached its `maxPlanItems`: every item still pending is skipped,
   * with the reason on the item and in the chat — a cap that quietly left work
   * undone would read as a finished plan.
   */
  private async skipOverLimit(pipeline: Pipeline, node: PipelineNodeRow, pending: PlanItemRow[], maxItems: number): Promise<void> {
    const reason = `Not run: the plan loop is limited to ${maxItems} item${maxItems === 1 ? '' : 's'} per run.`;
    for (const item of pending) {
      await pipelineRepository.updatePlanItem(item.id, { status: 'skipped', error: reason });
    }
    await this.updateNode(node.id, { status: 'completed', completedAt: new Date() });
    messageRepository.create({
      sessionId: pipeline.sessionId,
      role: 'system',
      content: `Plan loop limit reached (${maxItems} item${maxItems === 1 ? '' : 's'}). ` +
        `${pending.length} remaining item${pending.length === 1 ? ' was' : 's were'} skipped: ` +
        `${pending.map((i) => `"${i.title}"`).join(', ')}. Raise the limit on the pipeline template, or run them in a follow-up pipeline.`,
      metadata: { pipelineId: pipeline.id, stageId: node.id, pipelineEvent: 'plan_limit_reached' },
    }).catch((err: unknown) => coreLogger.error({ err }, 'background task failed in pipeline-manager'));
    getAgentService()['emit']({
      type: 'pipeline_event',
      userId: pipeline.userId,
      sessionId: pipeline.sessionId,
      data: { event: 'plan_limit_reached', pipelineId: pipeline.id, stageId: node.id, maxItems, skipped: pending.length },
      timestamp: new Date(),
    });
  }

  /** Claim the next pending plan item, or report the plan finished. */
  private async nextPlanItem(
    pipeline: Pipeline,
    node: PipelineNodeRow,
    claim = true,
  ): Promise<{ outcome: NodeOutcome; item: PlanItemRow | null }> {
    const items = await pipelineRepository.getPlanItems(pipeline.id);
    const next = items.find((i) => i.status === 'pending' || (!claim && i.status === 'running'));
    if (!next) {
      await this.updateNode(node.id, { status: 'completed', completedAt: new Date() });
      return { outcome: 'loop_done', item: null };
    }
    if (!claim) return { outcome: 'loop_next', item: null };
    const claimed = await pipelineRepository.updatePlanItem(next.id, { status: 'running' });
    recordRunEvent({
      runId: pipeline.sessionId,
      subject: 'plan_item',
      subjectId: next.id,
      event: 'item_started',
      payload: { pipelineId: pipeline.id, title: next.title, ordinal: next.ordinal },
    });

    getAgentService()['emit']({
      type: 'pipeline_event',
      userId: pipeline.userId,
      sessionId: pipeline.sessionId,
      data: {
        event: 'plan_item_started',
        pipelineId: pipeline.id,
        itemId: next.id,
        title: next.title,
        remaining: items.filter((i) => i.status === 'pending').length - 1,
      },
      timestamp: new Date(),
    });

    return { outcome: 'loop_next', item: claimed ?? next };
  }

  /**
   * Retries are used up and QA still says no. Ask a human instead of looping,
   * and instead of quietly accepting a failing verdict.
   *
   * Returns a stop result when the user aborts; `null` means "continue anyway",
   * which the walker treats as a pass.
   */
  /**
   * Run a `human` node: stop the walk and ask a person.
   *
   * No worker, no model, no cost. The question is the node's prompt template
   * with the same substitutions a step gets (`{{description}}`,
   * `{{previousOutput}}`, recipe params), and the answer becomes the node's
   * output — so the next node reads it exactly as it would read an agent's.
   *
   * Restart behaviour falls out of checkpointing: the snapshot is written
   * BEFORE the node runs, so a pause or a crash while the question is
   * outstanding resumes by asking again. An in-memory approval promise cannot
   * survive a restart, and re-asking is the honest recovery — the person may
   * never have seen the first one.
   */
  private async runHumanNode(args: {
    pipeline: Pipeline;
    node: PipelineNodeRow;
    stageTemplate: StageTemplate;
    description: string;
    paramVars: Record<string, string>;
    previousOutput: string;
    /** A QA verdict that sent the walk back here. */
    feedback?: QAValidationResult;
    context: AgentContext;
    title: string;
  }): Promise<{ output: string; raw: string; stopped?: { pipelineId: string; result: string } }> {
    const { pipeline, node, stageTemplate, description, paramVars, previousOutput, feedback, context, title } = args;
    const rootAgent = getAgentService();

    let question = expandPromptTemplate(stageTemplate.promptTemplate, {
      description,
      previousOutput,
      ...paramVars,
    });
    if (feedback) {
      question = `QA rejected the previous attempt:\n${feedback.feedback}\n` +
        `${feedback.issues.map((i) => `- ${i}`).join('\n')}\n\n${question}`;
    }
    const fields = stageTemplate.humanFields ?? [];
    const fieldText = fields.length
      ? `\n\nAnswer with one line per field:\n${fields
          .map((f) => `- ${f.label}${f.options?.length ? ` (${f.options.join(' / ')})` : ''}`)
          .join('\n')}`
      : '';

    await this.updateNode(node.id, { input: question, status: 'awaiting_approval' });
    // The approval helper publishes the waiting state with its request id.

    rootAgent['emit']({
      type: 'pipeline_event',
      userId: pipeline.userId,
      sessionId: pipeline.sessionId,
      // `fields` rides along so a client can draw a form. The answer comes back
      // as text either way — see `humanFields`, which is advisory by design.
      data: {
        event: 'human_input_required',
        pipelineId: pipeline.id,
        stageId: node.id,
        name: node.name,
        question,
        fields,
      },
      timestamp: new Date(),
    });

    const answer = await this.requestPipelineApproval(pipeline, node, rootAgent,
      `Pipeline "${title}" — ${node.name}${fieldText}`,
      question,
      context,
      // Buttons only when a single choice IS the answer; anything richer is
      // free text, which the approval channel already carries.
      fields.length === 1 && fields[0].options?.length ? fields[0].options : undefined,
      // An answer, not a go / no-go: choosing "No" answers "No".
      'question',
    ) as { approved: boolean; response?: string };

    if (!answer.approved) {
      await this.updateNode(node.id, { status: 'skipped' });
      await this.updatePipeline(pipeline.id, {
        status: 'paused',
        summary: `Waiting on "${node.name}" — the question was not answered.`,
      });
      recordRunEvent({
        runId: pipeline.sessionId,
        subject: 'pipeline_node',
        subjectId: node.nodeKey,
        event: 'node_failed',
        payload: { pipelineId: pipeline.id, name: node.name, reason: 'unanswered' },
      });
      return {
        output: '',
        raw: '',
        stopped: {
          pipelineId: pipeline.id,
          result: `Pipeline paused at "${node.name}": no answer. Resume to ask again.`,
        },
      };
    }

    const output = (answer.response ?? '').trim();
    await this.updateNode(node.id, {
      status: 'completed',
      output,
      completedAt: new Date(),
      approvedAt: new Date(),
    });
    await this.updatePipeline(pipeline.id, { status: 'running' });
    recordRunEvent({
      runId: pipeline.sessionId,
      subject: 'pipeline_node',
      subjectId: node.nodeKey,
      event: 'node_completed',
      payload: { pipelineId: pipeline.id, name: node.name, visit: node.visits, human: true },
    });

    rootAgent['emit']({
      type: 'pipeline_event',
      userId: pipeline.userId,
      sessionId: pipeline.sessionId,
      data: { event: 'stage_completed', pipelineId: pipeline.id, stageId: node.id, name: node.name },
      timestamp: new Date(),
    });

    // A human answer carries no handoff fence, so raw and stripped are the same.
    return { output, raw: output };
  }

  /**
   * Ask the user before a step that declared `requiresApproval` runs.
   * Approve / Skip / Stop, over the last handoff so the decision is made on
   * what the previous step actually produced.
   */
  /**
   * Sign a step off without asking (`autoApproveUnattended`, nobody watching
   * the run). Recorded as automatic in the run log, the chat and the node, so
   * it never reads as a person's yes. The gate commands are NOT approved with
   * it: an approval a person gave covers them (`approveGates`), this does not.
   */
  private async autoApproveNode(pipeline: Pipeline, node: PipelineNodeRow, what: string, context: AgentContext, independentStageGrant = false): Promise<boolean> {
    const at = new Date();
    const session = await sessionRepository.findById(pipeline.sessionId);
    const caller = { ...context, userId: pipeline.userId, workspaceId: pipeline.workspaceId, metadata: (session?.context ?? {}) as Record<string, unknown> };
    const current = await this.getPipeline(pipeline.id);
    const environment = hasPipelineAutonomy(caller) ? executionEnvironmentFor(caller) : undefined;
    const profile = current?.metadata?.permissionProfile as { approvedBy?: string; profile?: { autoApproveGates?: boolean } } | undefined;
    const granted = profile?.approvedBy === pipeline.userId && profile.profile?.autoApproveGates;
    if (!environment && !granted && !independentStageGrant) return false;
    const source = environment ? `environment ${environment.name} (${environment.id}, revision ${environment.revision})` : undefined;
    recordRunEvent({ runId: pipeline.sessionId, subject: 'pipeline_node', subjectId: node.nodeKey, event: 'result',
      payload: { pipelineId: pipeline.id, kind: 'gate_approval', response: null, decidedBy: null, decidedAt: at.toISOString(), decision: 'auto_approved', ...(environment ? { environmentId: environment.id, environmentRevision: environment.revision, approvedBy: pipeline.userId } : {}) } });
    await this.updateNode(node.id, { status: 'approved', approvedAt: at, ...(environment ? { approvedBy: pipeline.userId } : granted ? { approvedBy: profile.approvedBy } : {}) });
    await this.updatePipeline(pipeline.id, { status: 'running', summary: source ? `Approved under ${source}: ${what}.` : granted ? `Approved under this run’s permission profile: ${what}.` : `Approved automatically: ${what} (no one was watching this run).` });
    messageRepository.create({
      sessionId: pipeline.sessionId,
      role: 'system',
      content: source ? `Approved ${what} automatically under the owner’s saved ${source} policy. Tool execution still checks the current environment and explicit denials.` : granted ? `Approved ${what} under the permission profile approved by ${profile.approvedBy}. Commands remain limited to that profile.`
        : `Approved ${what} automatically: no one was watching this run, and the step is set to approve itself then. Gate commands still ask for their own permission.`,
      metadata: { pipelineId: pipeline.id, stageId: node.id, pipelineEvent: 'auto_approved' },
    }).catch((err: unknown) => coreLogger.error({ err }, 'background task failed in pipeline-manager'));
    getAgentService()['emit']({
      type: 'pipeline_event',
      userId: pipeline.userId,
      sessionId: pipeline.sessionId,
      data: { event: 'auto_approved', pipelineId: pipeline.id, stageId: node.id, name: node.name },
      timestamp: at,
    });
    return true;
  }

  private async requestPipelineApproval(
    pipeline: Pipeline, node: PipelineNodeRow, service: ReturnType<typeof getAgentService>,
    summary: string, question: string, context: AgentContext, options?: string[], kind?: 'gate' | 'question',
  ): Promise<unknown> {
    return this.laneApprovalTurn(pipeline.id, () => this.requestPipelineApprovalNow(pipeline, node, service, summary, question, context, options, kind));
  }

  private async requestPipelineApprovalNow(
    pipeline: Pipeline, node: PipelineNodeRow, service: ReturnType<typeof getAgentService>,
    summary: string, question: string, context: AgentContext, options?: string[], kind?: 'gate' | 'question',
  ): Promise<unknown> {
    let publishedId: string | undefined;
    try {
      return await service.requestApproval(summary, question, context, options, kind, async requestId => {
        publishedId = requestId;
        const current = await this.getPipeline(pipeline.id);
        const pendingApproval: PendingStageApproval = { kind: 'conversation', requestId, workerRequestId: null,
          stage: node.name, nodeKey: node.nodeKey, attemptId: '', fingerprint: null, hostServices: false,
          itemId: null, item: null, toolId: null, action: null, toolName: null, subject: question, reason: summary };
        if (!current || !await pipelineRepository.publishApproval(pipeline.id, pendingApproval,
          `Waiting for approval at "${node.name}".`)) throw new Error('Pipeline was stopped before its approval could be published');
      }, this.signals.get(pipeline.id));
    } finally {
      const current = await this.getPipeline(pipeline.id);
      if ((current?.metadata?.pendingApproval as PendingStageApproval | undefined)?.requestId === publishedId) {
        const { pendingApproval: _answered, ...metadata } = current?.metadata ?? {};
        await this.updatePipeline(pipeline.id, { status: current?.status === 'awaiting_approval' ? 'running' : current?.status, metadata });
      }
    }
  }

  private async approveStepNode(args: {
    pipeline: Pipeline;
    node: PipelineNodeRow;
    handoffChain: HandoffContext[];
    previousOutput: string;
    context: AgentContext;
    title: string;
    gates: PipelineGate[];
    /** Approve without asking: nobody is watching and the step allows it. */
    autoApprove?: boolean;
    independentAutoApprove?: boolean;
  }): Promise<'go' | 'skip' | 'stop'> {
    const { pipeline, node, handoffChain, previousOutput, context, title, gates } = args;
    const rootAgent = getAgentService();

    if (args.autoApprove) {
      if (await this.autoApproveNode(pipeline, node, `"${node.name}"`, context, args.independentAutoApprove)) return 'go';
    }

    await this.updateNode(node.id, { status: 'awaiting_approval' });
    // The approval helper publishes the waiting state with its request id.

    rootAgent['emit']({
      type: 'pipeline_event',
      userId: pipeline.userId,
      sessionId: pipeline.sessionId,
      data: { event: 'approval_required', pipelineId: pipeline.id, stageId: node.id, name: node.name },
      timestamp: new Date(),
    });

    const latest = handoffChain[handoffChain.length - 1];
    const summary = latest
      ? `Previous stage completed.\n\n**Work done:** ${latest.completedWork.slice(0, 1500)}` +
        (latest.decisions.length > 0 ? `\n\n**Decisions:** ${latest.decisions.join('; ')}` : '')
      : `Previous stage completed.\n\nResult:\n${previousOutput.slice(0, 2000)}`;

    const approval = await this.requestPipelineApproval(pipeline, node, rootAgent,
      `Pipeline "${title}" — ${summary}${gateNote(gates)}`,
      `Proceed with next stage: "${node.name}"?`,
      context,
      ['Approve', 'Skip', 'Stop Pipeline'],
    ) as { approved: boolean; response?: string; reason?: string };

    recordRunEvent({ runId: pipeline.sessionId, subject: 'pipeline_node', subjectId: node.nodeKey, event: 'result',
      payload: { pipelineId: pipeline.id, kind: 'gate_approval', response: approval.response ?? null,
        decidedBy: approval.response ? context.userId : null, decidedAt: new Date().toISOString(),
        decision: approval.response ? (approval.approved && approval.response !== 'Stop Pipeline' ? 'approved' : 'denied') : 'unanswered' } });
    if (!approval.approved || approval.response === 'Stop Pipeline') {
      await this.updateNode(node.id, { status: 'skipped' });
      await this.updatePipeline(pipeline.id, { status: 'paused', summary: unansweredApproval(approval)
        ? `Nobody answered the approval for "${node.name}" in time. Resume the pipeline to be asked again.`
        : `Stopped by user at stage: ${node.name}` });
      return 'stop';
    }
    if (approval.response === 'Skip') return 'skip';

    await this.updateNode(node.id, { status: 'approved', approvedAt: new Date(), approvedBy: context.userId });
    await this.updatePipeline(pipeline.id, { status: 'running', summary: `Approval granted for "${node.name}".`, ...await this.approveGates(pipeline.id, gates) });
    return 'go';
  }

  private async escalateQaFailure(args: {
    pipeline: Pipeline;
    node: PipelineNodeRow;
    qaResult: QAValidationResult;
    attempts: number;
    /** From the attempt ledger: set when an earlier attempt beat the last one. */
    bestAttemptNote?: string;
    context: AgentContext;
  }): Promise<{ pipelineId: string; result: string } | null> {
    const { pipeline, node, qaResult, attempts, context } = args;
    const best = args.bestAttemptNote ? `\n\n${args.bestAttemptNote}` : '';
    const rootAgent = getAgentService();

    if (context.metadata?.overnightRun === true) {
      const summary = `QA did not pass after ${attempts} attempts at "${node.name}". Overnight mode did not request a waiver. ${qaResult.feedback}${best}`;
      await this.updatePipeline(pipeline.id, { status: 'failed', summary });
      recordRunEvent({ runId: pipeline.sessionId, subject: 'pipeline_node', subjectId: node.nodeKey,
        event: 'node_failed', payload: { pipelineId: pipeline.id, reason: 'overnight_qa_exhausted', issues: qaResult.issues } });
      return { pipelineId: pipeline.id, result: summary };
    }
    coreLogger.warn({ pipelineId: pipeline.id, attempts }, 'QA validation exhausted retries, requesting human approval');

    rootAgent['emit']({
      type: 'pipeline_event',
      userId: pipeline.userId,
      sessionId: pipeline.sessionId,
      data: {
        event: 'qa_escalation', pipelineId: pipeline.id, qaStageId: node.id, attempts, issues: qaResult.issues,
        ...(args.bestAttemptNote ? { bestAttempt: args.bestAttemptNote } : {}),
      },
      timestamp: new Date(),
    });

    // The approval helper publishes the waiting state with its request id.

    const escalation = await this.requestPipelineApproval(pipeline, node, rootAgent,
      `QA validation failed after ${attempts} attempts.\n\nRemaining issues:\n${qaResult.issues.join('\n')}\n\nFeedback: ${qaResult.feedback}${best}`,
      `Continue pipeline despite QA failures, or abort?`,
      context,
      ['Continue Anyway', 'Abort Pipeline'],
    ) as { approved: boolean; response?: string };

    if (!escalation.approved || escalation.response === 'Abort Pipeline') {
      await this.updatePipeline(pipeline.id, {
        status: 'failed',
        summary: `QA failed after ${attempts} attempts. Aborted by user.\n\nIssues:\n${qaResult.issues.join('\n')}${best}`,
      });
      return {
        pipelineId: pipeline.id,
        result: `Pipeline aborted: QA failed after ${attempts} attempts.\n\nUnresolved issues:\n${qaResult.issues.join('\n')}${best}`,
      };
    }

    await this.updatePipeline(pipeline.id, { status: 'running' });
    coreLogger.info({ pipelineId: pipeline.id }, 'User approved continuing despite QA failures');
    return null;
  }

  /**
   * A refused spawn (`ConcurrencyLimitError`, the global agent cap) inside a
   * lane is a wait, not a failure: no step, retry or budget is spent and the
   * run does not pause; the lane shows why it waits. Outside lanes unchanged.
   */
  private async spawnWaitingForSlot<T>(pipelineId: string, spawn: () => Promise<T>): Promise<T> {
    const lane = laneScope.getStore();
    if (!lane || lane.pipelineId !== pipelineId) return spawn();
    for (let waited = false; ; waited = true) {
      try {
        const result = await spawn();
        if (waited) await lane.progress({ queueReason: undefined });
        return result;
      } catch (err) {
        if (!isConcurrencyLimitError(err) || this.signals.get(pipelineId)?.aborted) throw err;
        if (!waited) await lane.progress({ queueReason: 'waiting for a free agent slot' });
        await new Promise(resolve => setTimeout(resolve, LANE_POLL_MS));
      }
    }
  }

  private async updatePipeline(id: string, data: Partial<NewPipeline>, opts: { runWide?: boolean } = {}) {
    const lane = laneScope.getStore();
    const inLane = lane?.pipelineId === id;
    // `runWide`: a budget pause stays the run's (R5); it is not one lane's block.
    if (lane && inLane && !opts.runWide) {
      // A lane never pauses, fails or re-labels the run (R5). Its pause or
      // failure is its own block; a user stop (`stopped`) stays run-wide; the
      // waiting state of the approval it holds is the run's to show.
      const { status, summary, currentNodeKey: _node, completedAt: _done, ...rest } = data;
      if (status === 'paused' || status === 'failed') lane.block ??= summary ?? `Lane ${status}`;
      const keep: Partial<NewPipeline> = { ...rest };
      if (status === 'stopped' || (lane.holdsApproval && (status === 'awaiting_approval' || status === 'running'))) {
        keep.status = status;
        if (summary !== undefined) keep.summary = summary;
      }
      if (!Object.keys(keep).length) return;
      data = keep;
    }
    // The walker writes back metadata it read earlier: the token pool (raised
    // while running, R6) and the per-item token counts are the stored ones. A
    // lane's copy is also stale on the run's controls: a user pause request,
    // and the approval prompt another lane holds. Merged in the same UPDATE.
    await pipelineRepository.updatePipeline(id, data, { keepStored: [...RUN_KEPT, ...(inLane ? ['pauseRequested', ...(lane!.holdsApproval ? [] : ['pendingApproval'])] : [])] });
  }

  /**
   * Run `fn` (one approval prompt and its wait) as the run's only open prompt
   * when called from a lane: the prompt slot on the run is single, so lanes
   * take turns, and a lane waiting for its turn or its answer blocks no other.
   */
  private async laneApprovalTurn<T>(pipelineId: string, fn: () => Promise<T>): Promise<T> {
    const lane = laneScope.getStore();
    if (!lane || lane.pipelineId !== pipelineId) return fn();
    let turn = laneApprovals.get(pipelineId);
    if (!turn) laneApprovals.set(pipelineId, turn = new Semaphore(1));
    return turn.run(async () => {
      lane.holdsApproval = true;
      try {
        return await fn();
      } finally {
        lane.holdsApproval = false;
      }
    });
  }

  private async updateNode(id: string, data: Partial<NewPipelineNode>) {
    await this.db
      .update(pipelineNodes)
      .set(data)
      .where(eq(pipelineNodes.id, id));
  }
}

// Singleton
let instance: PipelineManager | null = null;

export function getPipelineManager(): PipelineManager {
  if (!instance) {
    instance = new PipelineManager();
  }
  return instance;
}
