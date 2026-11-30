import { randomUUID } from 'node:crypto';
import { coordinatorCriterion } from '@/core/agent/pipeline-environment';
import type { ToolManifest } from '@/core/types';
import { pipelineRepository } from '@/db/repositories/pipeline-repository';
import { checkDependencies, normalizeParallel, normalizeTouches } from '@/shared/pipeline-lanes';
import { toolLogger } from '@/utils/logger';
import { BaseTool, createParameterSchema } from '../base-tool';

/**
 * plan — read and revise the plan of the pipeline the caller is running in.
 *
 * The plan is the list a `foreach` node iterates, and it is deliberately LIVE:
 * a planner writes the initial items, and any later node may append what it
 * discovers instead of either doing that work out of turn or dropping it. The
 * loop re-reads the list every pass, so an appended item is picked up in the
 * same run.
 *
 * Scoping is not negotiable: every call resolves the pipeline from the caller's
 * own context, never from an argument. A worker that could name the pipeline
 * could name someone else's.
 */
export class PlanTool extends BaseTool {
  readonly id = 'plan';
  readonly name = 'Plan';
  readonly version = '1.0.0';
  readonly description =
    "Read and revise the running pipeline's plan — the list of work items the pipeline loops over.";

  getManifest(): ToolManifest {
    return {
      id: this.id,
      name: this.name,
      version: this.version,
      description: this.description,
      permissions: [
        { action: 'read', description: "Read the running pipeline's plan", defaultLevel: 'ALLOW' },
        { action: 'write', description: "Add or update items on the running pipeline's plan", defaultLevel: 'ALLOW' },
      ],
      tools: [
        {
          name: 'add_items',
          description: 'Append work items to the running pipeline plan.',
          parameters: {
            items: { type: 'array', description: 'Items to append', required: true },
          },
          returns: 'The appended items',
        },
        {
          name: 'list_items',
          description: 'List the running pipeline plan with each item’s status.',
          parameters: {},
          returns: 'The plan items in iteration order',
        },
        {
          name: 'update_item',
          description: 'Change one plan item’s title, detail, or status.',
          parameters: {
            id: { type: 'string', description: 'Plan item id', required: true },
          },
          returns: 'The updated item',
        },
      ],
    };
  }

  /**
   * The pipeline this caller belongs to. Injected by the pipeline manager into
   * the worker context; absent for anything not running inside a pipeline,
   * which is a refusal rather than a fallback.
   */
  private pipelineIdOf(context: { metadata?: Record<string, unknown> | unknown }): string | null {
    const meta = (context.metadata ?? {}) as Record<string, unknown>;
    const id = meta.pipelineId;
    return typeof id === 'string' && id.length > 0 ? id : null;
  }

  private nodeKeyOf(context: { metadata?: Record<string, unknown> | unknown }): string | null {
    const meta = (context.metadata ?? {}) as Record<string, unknown>;
    const key = meta.nodeKey;
    return typeof key === 'string' && key.length > 0 ? key : null;
  }

  protected async registerTools(): Promise<void> {
    this.registerTool(
      'add_items',
      'Append work items to the plan of the pipeline you are running in. Use this when you are the ' +
        'planning step, and use it again whenever you DISCOVER work that is out of scope for the item ' +
        'you were given — the loop picks up appended items in the same run. Each item should be one ' +
        'independently completable piece of work.',
      createParameterSchema({
        beforeItemId: { type: 'string', description: 'Insert these prerequisites before an existing item in this pipeline, instead of appending after later phases.' },
        items: {
          type: 'array',
          description:
            'Items to append. Each is `{ "title": string, "detail"?: string, "acceptance"?: string[], ' +
            '"dependsOn"?: string[], "touches"?: string[], "parallel"?: "auto"|"serial" }`. ' +
            '`acceptance` lists what "done" means for the item, one checkable statement each — the QA ' +
            'stage must report every one as met or not met, with evidence. `dependsOn` names the items ' +
            'that must be merged first (an existing item id, or the exact title of an item in this ' +
            'batch). `touches` lists what the item changes: repository-relative paths or globs (`*` ' +
            'within a path segment, `**` across segments) and named shared resources (`db-schema`, ' +
            '`CHANGELOG`). Omitting `touches` means "touches everything": the item never runs beside ' +
            'another one. A plain string is accepted and read as the title.',
          required: true,
          items: { type: 'object' },
        },
      }),
      async (args, context) => {
        const pipelineId = this.pipelineIdOf(context);
        if (!pipelineId) return { error: 'Not running inside a pipeline — there is no plan to add to.' };

        const raw = Array.isArray(args.items) ? args.items : [];
        let parsed: Array<{ title: string; detail?: string; acceptance?: string[]; dependsOn: string[]; touches: string[] | null; parallel: 'auto' | 'serial' }>;
        try {
          parsed = raw
            .map((item) => {
              if (typeof item === 'string') return { title: item.trim(), dependsOn: [], touches: null, parallel: 'auto' as const };
              const rec = (item ?? {}) as Record<string, unknown>;
              if (rec.dependsOn !== undefined && (!Array.isArray(rec.dependsOn) || rec.dependsOn.some(dep => typeof dep !== 'string'))) {
                throw new Error('dependsOn must be an array of item ids or titles');
              }
              return {
                title: String(rec.title ?? '').trim(),
                detail: rec.detail == null ? undefined : String(rec.detail),
                acceptance: normalizeAcceptance(rec.acceptance),
                dependsOn: (rec.dependsOn as string[] | undefined) ?? [],
                touches: normalizeTouches(rec.touches),
                parallel: normalizeParallel(rec.parallel),
              };
            })
            .filter((item) => item.title.length > 0);
        } catch (err) {
          return { error: (err as Error).message };
        }

        if (parsed.length === 0) return { error: 'No items with a title were provided.' };
        const coordinatorOnly = parsed.flatMap(item => item.acceptance ?? []).find(coordinatorCriterion);
        if (coordinatorOnly) return { error: `Coordinator-only acceptance criterion: ${coordinatorOnly}. Ask the coordinator to update the visible plan; item acceptance must describe work the stage can verify.` };

        const existing = await pipelineRepository.getPlanItems(pipelineId);
        const fresh = withoutDuplicates(existing, parsed);
        const duplicates = parsed.length - fresh.length;
        if (fresh.length === 0) return { added: 0, duplicates, items: [] };

        // R1: ids are assigned here so an item can depend on another of the same batch by title.
        const ids = fresh.map(() => randomUUID());
        const resolve = (ref: string): string | undefined => existing.find(item => item.id === ref)?.id
          ?? ids[fresh.findIndex(item => item.title === ref)] ?? existing.find(item => item.title === ref)?.id;
        let rows: Array<{ id: string; title: string; dependsOn: string[] }>;
        try {
          rows = fresh.map((item, i) => ({ id: ids[i], title: item.title, dependsOn: item.dependsOn.map(ref => {
            const id = resolve(ref);
            if (!id) throw new Error(`Unknown dependsOn reference "${ref}" on item "${item.title}": name an existing item id or a title in this batch`);
            return id;
          }) }));
          checkDependencies([...existing.map(item => ({ id: item.id, title: item.title, dependsOn: item.dependsOn })), ...rows]);
        } catch (err) {
          return { error: (err as Error).message };
        }

        const start = await pipelineRepository.nextPlanOrdinal(pipelineId);
        const created = await pipelineRepository.addPlanItems(
          fresh.map((item, i) => ({
            id: ids[i],
            pipelineId,
            ordinal: start + i,
            title: item.title,
            detail: item.detail,
            acceptance: item.acceptance,
            dependsOn: rows[i].dependsOn,
            touches: item.touches,
            parallel: item.parallel,
            createdByNodeKey: this.nodeKeyOf(context),
          })),
          typeof args.beforeItemId === 'string' ? args.beforeItemId : undefined,
        );
        toolLogger.info({ pipelineId, added: created.length }, 'Plan items appended');
        return { added: created.length, ...(duplicates ? { duplicates } : {}), items: created.map((i) => ({ id: i.id, ordinal: i.ordinal, title: i.title })) };
      },
      { permissionAction: 'write', recoverySafe: true },
    );

    this.registerTool(
      'list_items',
      'List the plan of the pipeline you are running in, with each item’s status. Use it to check ' +
        'what is already planned before appending something that is a duplicate.',
      createParameterSchema({}),
      async (_args, context) => {
        const pipelineId = this.pipelineIdOf(context);
        if (!pipelineId) return { error: 'Not running inside a pipeline — there is no plan to read.' };
        const items = await pipelineRepository.getPlanItems(pipelineId);
        return items.map((i) => ({
          id: i.id, ordinal: i.ordinal, title: i.title, detail: i.detail,
          ...(i.acceptance?.length ? { acceptance: i.acceptance } : {}),
          ...(i.dependsOn?.length ? { dependsOn: i.dependsOn } : {}),
          touches: i.touches, parallel: i.parallel,
          status: i.status,
        }));
      },
      { permissionAction: 'read' },
    );

    this.registerTool(
      'update_item',
      'Change one plan item — its title, its detail, or its status. Mark an item `skipped` when it ' +
        'turns out to be unnecessary; do NOT mark an item `done` yourself, the pipeline does that when ' +
        'the item has actually been carried through the loop.',
      createParameterSchema({
        id: { type: 'string', description: 'Plan item id (from list_items)', required: true },
        title: { type: 'string', description: 'New title' },
        detail: { type: 'string', description: 'New detail' },
        status: { type: 'string', description: "New status: 'pending' or 'skipped'", enum: ['pending', 'skipped'] },
      }),
      async (args, context) => {
        const pipelineId = this.pipelineIdOf(context);
        if (!pipelineId) return { error: 'Not running inside a pipeline — there is no plan to update.' };

        const id = String(args.id ?? '');
        const items = await pipelineRepository.getPlanItems(pipelineId);
        // Scope check: an id from another pipeline must not resolve here.
        const item = items.find((i) => i.id === id);
        if (!item) return { error: `No plan item '${id}' on this pipeline.` };
        // A settled item stays settled. Flipping `done` back to `pending` hands
        // the loop the same item again on the next pass, forever.
        if (item.status === 'done' || item.status === 'failed') {
          return { error: `Plan item '${id}' is already ${item.status} and cannot be reopened.` };
        }

        const patch: Record<string, unknown> = {};
        if (typeof args.title === 'string' && args.title.trim()) patch.title = args.title.trim();
        if (typeof args.detail === 'string') patch.detail = args.detail;
        // Acceptance criteria are deliberately NOT editable here: the worker
        // being audited could otherwise delete the check on its own work. The
        // planner sets them with `add_items`; a person edits them via the API.
        // `done` and `failed` are the pipeline's to set — a worker claiming an
        // item is finished is exactly the self-report the evidence gates exist
        // to stop counting as proof.
        if (args.status === 'pending' || args.status === 'skipped') patch.status = args.status;
        if (Object.keys(patch).length === 0) return { error: 'Nothing to update.' };

        const updated = await pipelineRepository.updatePlanItem(id, patch);
        return updated ? { id: updated.id, title: updated.title, status: updated.status } : { error: 'Update failed.' };
      },
      { permissionAction: 'write', recoverySafe: true },
    );
  }
}

/** Items whose title is not already on the plan (any status) or earlier in the batch (#23). */
export function withoutDuplicates<T extends { title: string }>(existing: Array<{ title: string }>, items: T[]): T[] {
  const norm = (title: string) => title.toLowerCase().replace(/\s+/g, ' ').trim();
  const seen = new Set(existing.map(item => norm(item.title)));
  return items.filter(item => !seen.has(norm(item.title)) && !!seen.add(norm(item.title)));
}

/**
 * Acceptance criteria as a clean list: a string or an array of strings,
 * trimmed, empties dropped, capped so a runaway planner cannot turn one item
 * into a QA checklist longer than the work. Undefined when nothing usable.
 */
export function normalizeAcceptance(value: unknown): string[] | undefined {
  const raw = typeof value === 'string' ? [value] : Array.isArray(value) ? value : [];
  const list = raw
    .filter((v): v is string => typeof v === 'string')
    .map((v) => v.trim())
    .filter((v) => v.length > 0)
    .slice(0, MAX_ACCEPTANCE);
  return list.length > 0 ? list : undefined;
}

const MAX_ACCEPTANCE = 12;

export default PlanTool;
