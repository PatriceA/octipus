/**
 * Node side of tests/qa_gate_parity.rs: runs each op in argv[2] through the
 * real functions in src/core/agent (pipeline-manager.ts `parseQAResult`,
 * `parseProseVerdict`, `gateQaVerdict` and the verdict-contract prompts;
 * handoff.ts; attempt-ledger.ts) and prints one JSON array of answers.
 *
 * No database: `verificationEvidenceRepository.record` is captured instead of
 * written, and the decision model is unbound (`getModelForTopic` → null), as
 * on an install without one. Handoff ids and timestamps are fixed afterwards.
 *
 *   qa-gate-peer.ts < ops.json   (the ops are too long for argv)
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync } from 'node:fs';
import { getModelRegistry } from '@/models/model-registry';
import { verificationEvidenceRepository } from '@/db/repositories/verification-evidence-repository';
import {
  aliasVerdict, auditScopeBefore, incompleteAttemptNote, PipelineManager, qaCriteriaInstruction,
  qaVerdictCorrectionInput, verdictFenceBodies, withQaVerdictContract,
} from '@/core/agent/pipeline-manager';
import { createHandoffContext, formatHandoffChain, parseStructuredHandoff, stripHandoffBlock, stripPipelineControlBlocks, type HandoffContext } from '@/core/agent/handoff';
import { attemptFromVerdict, describeBestAttempt, type QaAttempt } from '@/core/agent/attempt-ledger';

let evidence: Array<Record<string, unknown>> = [];
(verificationEvidenceRepository as unknown as Record<string, unknown>).record = async (row: Record<string, unknown>) => {
  evidence.push({ kind: row.kind, passed: row.passed, confidence: row.confidence ?? null, detail: row.detail });
  return row;
};
(getModelRegistry() as unknown as Record<string, unknown>).getModelForTopic = async () => null;

const manager = new PipelineManager() as unknown as {
  parseQAResult(o: string): unknown;
  parseProseVerdict(o: string): unknown;
  gateQaVerdict(o: string, s: unknown[], e: Record<string, unknown>, a: string[]): Promise<unknown>;
};
const fixed = (h: HandoffContext) => ({ ...h, id: 'handoff-1', timestamp: new Date('2026-12-04T06:00:00.000Z') });

const ops = JSON.parse(readFileSync(0, 'utf8')) as Array<Record<string, any>>;
const out: unknown[] = [];
for (const op of ops) {
  switch (op.fn) {
    case 'parse': out.push(manager.parseQAResult(op.output) ?? null); break;
    case 'prose': out.push(manager.parseProseVerdict(op.output) ?? null); break;
    case 'alias': out.push(aliasVerdict(op.raw) ?? null); break;
    case 'fences': out.push(verdictFenceBodies(op.output)); break;
    case 'gate': {
      evidence = [];
      const verdict = await manager.gateQaVerdict(op.output, op.scope, {
        sessionId: 's', pipelineId: 'p', stageName: 'QA',
        ...(op.checkScope ? { checkScope: op.checkScope } : {}),
        ...(op.repairAttempt !== undefined ? { repairAttempt: op.repairAttempt } : {}),
      }, op.acceptance);
      // `recordQaEvidence` is not awaited by the gate; let it land.
      await new Promise((r) => setImmediate(r));
      out.push({ verdict, evidence });
      break;
    }
    case 'contract': out.push(withQaVerdictContract(op.input, op.rejection ?? undefined, op.acceptance)); break;
    case 'correction': out.push(qaVerdictCorrectionInput(op.report, op.reason, op.handsOff, op.acceptance)); break;
    case 'criteria': out.push(qaCriteriaInstruction(op.acceptance)); break;
    case 'incomplete': out.push(incompleteAttemptNote(op.text)); break;
    case 'scope':
      out.push(auditScopeBefore(op.qaIndex, op.names, op.produces,
        new Map(Object.entries(op.confidence as Record<string, 'high' | 'medium' | 'low'>).map(([k, v]) => [Number(k), v]))));
      break;
    case 'handoff': {
      const h = fixed(await createHandoffContext({ from: op.from, to: op.to, originalRequest: op.originalRequest, stageOutput: op.stageOutput }));
      out.push({ handoff: JSON.parse(JSON.stringify(h)), formatted: formatHandoffChain([h]) });
      break;
    }
    case 'chain': {
      const chain = await Promise.all((op.outputs as Array<Record<string, any>>).map(async (o) =>
        fixed(await createHandoffContext({ from: o.from, to: o.to, originalRequest: op.originalRequest, stageOutput: o.stageOutput }))));
      out.push(formatHandoffChain(chain));
      break;
    }
    case 'structured': out.push(parseStructuredHandoff(op.output) ?? null); break;
    case 'strip': out.push({ handoff: stripHandoffBlock(op.output), control: stripPipelineControlBlocks(op.output) }); break;
    case 'attempt': out.push(attemptFromVerdict(op.verdict, op.acceptance, op.attempt, op.head ?? undefined)); break;
    case 'best': out.push(describeBestAttempt(op.attempts as QaAttempt[])); break;
    default: throw new Error(`unknown op ${String(op.fn)}`);
  }
}
console.log(JSON.stringify(out));
