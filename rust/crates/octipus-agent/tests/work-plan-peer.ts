/**
 * Node side of tests/work_plan_parity.rs: runs the ops in argv[2] through
 * src/shared/work-plan.ts on one evolving state (what
 * `sessions.metadata.workPlan` holds) and prints one JSON array of answers.
 * `update` reads its arguments as the update_work_plan tool does
 * (src/core/agent/work-plan-tools.ts). Time and new ids are fixed per op.
 *
 *   work-plan-peer.ts '<json ops>'
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { ZodError } from 'zod';
import {
  addPlanFeedback, emptyWorkPlan, expandWorkPlanPatch, formatWorkPlan, planPatchSchema, planUpdateSchema,
  reviseWorkPlan, type WorkPlanState, workPlanStateSchema,
} from '@/shared/work-plan';

let now = '';
let ids = 0;
Date.prototype.toISOString = () => now;
Object.defineProperty(globalThis.crypto, 'randomUUID', { value: () => `id-${++ids}` });

const ops = JSON.parse(process.argv[2]) as Array<Record<string, unknown>>;
let state: WorkPlanState = emptyWorkPlan();
const out: unknown[] = [];
for (const op of ops) {
  now = (op.now as string | undefined) ?? '';
  try {
    switch (op.fn) {
      case 'load':
        state = workPlanStateSchema.parse(op.stored) as WorkPlanState;
        out.push({ state });
        break;
      case 'update': {
        const args = op.args as Record<string, unknown>;
        const input = args.steps === undefined && args.newPlan !== true
          ? expandWorkPlanPatch(state, planPatchSchema.parse(args))
          : planUpdateSchema.parse(args);
        state = reviseWorkPlan(state, input);
        out.push({ state });
        break;
      }
      case 'feedback':
        state = addPlanFeedback(state, (op.planId as string | undefined) ?? state.current?.id ?? '',
          (op.revision as number | undefined) ?? state.revision, op.text as string);
        out.push({ state });
        break;
      case 'format':
        out.push({ text: formatWorkPlan(state, op.compact === true) });
        break;
      default:
        throw new Error(`unknown op ${String(op.fn)}`);
    }
  } catch (err) {
    out.push(err instanceof ZodError ? { invalid: true } : { error: (err as Error).message });
  }
}
console.log(JSON.stringify(out));
