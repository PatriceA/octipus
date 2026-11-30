import { and, eq, isNull, or, sql } from 'drizzle-orm';
import { getDb } from '@/db/postgres';
import type { PipelineStepConfig, RecipeParameter } from '@/db/schema/pipeline-templates';
import { pipelineTemplates } from '@/db/schema/pipeline-templates';
import { validateRecipeParameterDefs, validateRecipeParameterRefs } from './recipe-params';
import { getRoleConfig } from './roles';
import { isLaneName, isRegisteredRole } from './role-registry';
import type { AgentRole, PipelineStageType } from './types';
import { coreLogger } from '@/utils/logger';

/**
 * The role a recipe step runs as, from its free-text `topic`.
 *
 * - A registered role: that role.
 * - A LANE name (`everyday`, `build`, …) that is not a role: `general`, with a
 *   warning. Recipes were saved with lane names in `topic` and always ran as
 *   `general` (the old silent fallback of `getRoleConfig`); a stored recipe
 *   keeps running exactly as it did. New recipes are refused one
 *   (`recipeStepRoleErrors`).
 * - Anything else: the text itself, so a role that has been removed (its
 *   plugin disabled) fails by name (`stageContractErrors`, `UnknownRoleError`)
 *   instead of running as `general`.
 */
export function stageRoleOf(topic: string | undefined): AgentRole {
  const t = topic || 'general';
  if (isRegisteredRole(t)) return t;
  if (isLaneName(t)) {
    coreLogger.warn({ topic: t }, 'Recipe step names a lane, not a role; it runs as general, as it always has');
    return 'general';
  }
  return t as AgentRole;
}

/**
 * Save-time check of a recipe's steps against the role registry: every step
 * that runs a worker names a registered role. A lane name is refused here
 * (it would run as `general`, which is not what the editor shows); an
 * unregistered name is refused too.
 */
export function recipeStepRoleErrors(steps: ReadonlyArray<Pick<PipelineStepConfig, 'name' | 'topic' | 'stageType'>>): string[] {
  const errors: string[] = [];
  steps.forEach((step, i) => {
    if (step.stageType === 'human_input' || !step.topic?.trim()) return;
    if (isRegisteredRole(step.topic)) return;
    errors.push(isLaneName(step.topic)
      ? `Stage ${i + 1}: '${step.topic}' is a model lane, not a role; pick the role that does this step.`
      : `Stage ${i + 1}: '${step.topic}' is not a registered role.`);
  });
  return errors;
}

export interface StageTemplate {
  name: string;
  role: AgentRole;
  requiresApproval: boolean;
  promptTemplate: string;
  stageType?: PipelineStageType;
  maxRetries?: number;
  retryTargetStage?: number;
  /** Declares the stage must leave files behind — see PipelineStepConfig. */
  producesArtifacts?: boolean;
  /** Declares the stage must EXECUTE something — see PipelineStepConfig. */
  runsCommands?: boolean;
  verifyCommand?: string;
  /** Opt-in: this stage's shell reaches host services — see PipelineStepConfig. */
  hostServices?: boolean;
  /** Tool ids this stage may use, narrowing its role's default set. */
  toolIds?: string[];
  /** Declares the stage must NOT change the workspace — see PipelineStepConfig. */
  readOnly?: boolean;
  /** Declares the stage executes an approved plan — see PipelineStepConfig. */
  mechanical?: boolean;
  /** Declares the stage repeats once per plan item — see PipelineStepConfig. */
  loopOverPlan?: boolean;
  /** Declares the stage writes the plan — see PipelineStepConfig. */
  producesPlan?: boolean;
  /** Cap on plan items its loop runs — see PipelineStepConfig. */
  maxPlanItems?: number;
  /** Template default for parallel plan items — see PipelineStepConfig. */
  maxParallelItems?: number;
  /** Skills loaded in full into the stage worker — see PipelineStepConfig. */
  skillIds?: string[];
  /** Let the decision model add skills for the task — see PipelineStepConfig. */
  autoSkills?: boolean;
  /** Sign off on its own when nobody is watching — see PipelineStepConfig. */
  autoApproveUnattended?: boolean;
  /** Answer shape for a `human_input` stage — see PipelineStepConfig. */
  humanFields?: { key: string; label: string; options?: string[] }[];
  /** Per-visit token cap for this stage's worker — see PipelineStepConfig. */
  maxTokens?: number;
}

export interface PipelineTemplate {
  type: string;
  stages: StageTemplate[];
  /** Recipe parameters this template accepts (empty for unparameterized templates). */
  parameters: RecipeParameter[];
}

/**
 * Convert a DB PipelineStepConfig to a StageTemplate.
 */
export function stepConfigToStageTemplate(step: PipelineStepConfig): StageTemplate {
  return {
    name: step.name,
    // A `human_input` step has no worker to route, so its topic is optional;
    // the role is carried for display only.
    role: stageRoleOf(step.topic),
    requiresApproval: step.requiresApproval,
    promptTemplate: step.promptTemplate || `Execute: ${step.name}\n\n{{description}}\n\n{{previousOutput}}`,
    stageType: step.stageType,
    maxRetries: step.maxRetries,
    retryTargetStage: step.retryTargetStage,
    // Both declarations must be carried explicitly. This mapper enumerates
    // fields, so a new flag that is not listed here is silently dropped between
    // the template and the gate that reads it — the stage then declares
    // something the gate never hears about.
    producesArtifacts: step.producesArtifacts,
    runsCommands: step.runsCommands,
    verifyCommand: step.verifyCommand,
    hostServices: step.hostServices,
    readOnly: step.readOnly,
    mechanical: step.mechanical,
    loopOverPlan: step.loopOverPlan,
    producesPlan: step.producesPlan,
    maxPlanItems: step.maxPlanItems,
    maxParallelItems: step.maxParallelItems,
    skillIds: step.skillIds,
    autoSkills: step.autoSkills,
    autoApproveUnattended: step.autoApproveUnattended,
    humanFields: step.humanFields,
    maxTokens: step.maxTokens,
    toolIds: step.toolIds,
  };
}

/**
 * Get a pipeline template by name or ID from the database.
 * Falls back to a single-stage general template if not found.
 */
export async function getPipelineTemplate(nameOrId: string, userId?: string): Promise<PipelineTemplate> {
  const db = getDb();
  const isUUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(nameOrId);

  // 1. Exact match by name or UUID, within what this user may run.
  //
  // `pipeline_templates.name` is not unique and a name lookup used to search
  // EVERY row, so two users with a recipe called `deploy` could have one
  // authorized and the other executed. Scoped to the same set
  // `listAvailableTemplates` returns — own recipes, presets, and unowned rows —
  // so a name means the same template at check time and at run time.
  const nameOrIdMatch = isUUID
    ? or(eq(pipelineTemplates.name, nameOrId), eq(pipelineTemplates.id, nameOrId))
    : eq(pipelineTemplates.name, nameOrId);
  const visible = userId
    ? or(eq(pipelineTemplates.userId, userId), eq(pipelineTemplates.isPreset, true), isNull(pipelineTemplates.userId))
    : undefined;
  const exactConditions = visible ? and(nameOrIdMatch, visible) : nameOrIdMatch;

  const results = await db
    .select()
    .from(pipelineTemplates)
    .where(exactConditions)
    .limit(1);

  if (results.length > 0) {
    const template = results[0];
    const steps = template.steps as PipelineStepConfig[];
    return {
      type: template.name,
      stages: steps.map(stepConfigToStageTemplate),
      parameters: (template.parameters as RecipeParameter[]) ?? [],
    };
  }

  // 2. Fuzzy match: case-insensitive LIKE search (handles "Full Development Cycle" → "full-development-cycle")
  const fuzzyResults = await db
    .select()
    .from(pipelineTemplates)
    .where(sql`LOWER(${pipelineTemplates.name}) LIKE LOWER(${'%' + nameOrId.replace(/\s+/g, '%') + '%'})`)
    .limit(1);

  if (fuzzyResults.length > 0) {
    const template = fuzzyResults[0];
    const steps = template.steps as PipelineStepConfig[];
    return {
      type: template.name,
      stages: steps.map(stepConfigToStageTemplate),
      parameters: (template.parameters as RecipeParameter[]) ?? [],
    };
  }

  // Fallback: single-stage general pipeline
  return {
    type: 'general',
    stages: [
      {
        name: 'Execute',
        role: 'general',
        requiresApproval: false,
        promptTemplate: `Complete the following task:\n\n{{description}}`,
      },
    ],
    parameters: [],
  };
}

/**
 * List all available pipeline templates for a user (their own + presets).
 */
export async function listAvailableTemplates(userId?: string): Promise<Array<{ id: string; name: string; description: string | null; stageCount: number; isPreset: boolean }>> {
  const db = getDb();

  const conditions = userId
    ? or(eq(pipelineTemplates.userId, userId), eq(pipelineTemplates.isPreset, true), isNull(pipelineTemplates.userId))
    : or(eq(pipelineTemplates.isPreset, true), isNull(pipelineTemplates.userId));

  const templates = await db
    .select()
    .from(pipelineTemplates)
    .where(conditions);

  return templates.map(t => ({
    id: t.id,
    name: t.name,
    description: t.description,
    stageCount: (t.steps as PipelineStepConfig[]).length,
    isPreset: t.isPreset,
  }));
}

/** Like listAvailableTemplates but includes each recipe's typed parameters. */
export async function listRecipes(userId?: string): Promise<
  Array<{ id: string; name: string; description: string | null; stageCount: number; isPreset: boolean; parameters: RecipeParameter[] }>
> {
  const db = getDb();
  const conditions = userId
    ? or(eq(pipelineTemplates.userId, userId), eq(pipelineTemplates.isPreset, true), isNull(pipelineTemplates.userId))
    : or(eq(pipelineTemplates.isPreset, true), isNull(pipelineTemplates.userId));
  const templates = await db.select().from(pipelineTemplates).where(conditions);
  return templates.map((t) => ({
    id: t.id,
    name: t.name,
    description: t.description,
    stageCount: (t.steps as PipelineStepConfig[]).length,
    isPreset: t.isPreset,
    parameters: (t.parameters as RecipeParameter[]) ?? [],
  }));
}

/** Portable recipe shape for export/import (no ids, no ownership, no timestamps). */
export interface RecipeExport {
  octipusRecipe: 1;
  name: string;
  description: string | null;
  steps: PipelineStepConfig[];
  parameters: RecipeParameter[];
}

/** Serialize a recipe to a portable JSON string for sharing. */
export async function exportRecipe(nameOrId: string, userId?: string): Promise<string> {
  const db = getDb();
  const isUUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(nameOrId);
  const match = isUUID
    ? or(eq(pipelineTemplates.id, nameOrId), eq(pipelineTemplates.name, nameOrId))
    : eq(pipelineTemplates.name, nameOrId);
  // Ownership scope: a user can export their own recipes + presets/global ones,
  // never another user's private recipe (else any UUID leaks it).
  const where = userId
    ? and(match, or(eq(pipelineTemplates.userId, userId), eq(pipelineTemplates.isPreset, true), isNull(pipelineTemplates.userId)))
    : match;
  const [row] = await db.select().from(pipelineTemplates).where(where).limit(1);
  if (!row) throw new Error(`Recipe "${nameOrId}" not found`);
  const payload: RecipeExport = {
    octipusRecipe: 1,
    name: row.name,
    description: row.description,
    steps: (row.steps as PipelineStepConfig[]) ?? [],
    parameters: (row.parameters as RecipeParameter[]) ?? [],
  };
  return JSON.stringify(payload, null, 2);
}

/**
 * Parse + validate an exported recipe JSON string. Throws (fail loud) on a bad
 * envelope or invalid parameter defs. Returns the rows for insertion (caller
 * supplies userId).
 */
export function parseRecipeExport(json: string): RecipeExport {
  let parsed: unknown;
  try {
    parsed = JSON.parse(json);
  } catch {
    throw new Error('invalid recipe JSON');
  }
  const obj = parsed as Partial<RecipeExport>;
  if (!obj || obj.octipusRecipe !== 1 || typeof obj.name !== 'string' || !Array.isArray(obj.steps)) {
    throw new Error('not a valid octipus recipe export (expected { octipusRecipe: 1, name, steps })');
  }
  // Light shape-check each step — a malformed import shouldn't reach the runtime
  // with a non-string topic/name (deeper role validation falls back to general).
  for (const [i, step] of (obj.steps as unknown[]).entries()) {
    const s = step as Partial<PipelineStepConfig>;
    if (!s || typeof s.name !== 'string' || typeof s.topic !== 'string') {
      throw new Error(`recipe step ${i} is malformed (name and topic must be strings)`);
    }
  }
  // Validate parameter defs with the same schema used at create time.
  const parameters = validateRecipeParameterDefs(obj.parameters ?? []);
  // Reject an import whose stages reference an undeclared {{param.x}} — same
  // fail-loud rule as the create/update API paths.
  validateRecipeParameterRefs(obj.steps as PipelineStepConfig[], parameters);
  return {
    octipusRecipe: 1,
    name: obj.name,
    description: obj.description ?? null,
    steps: obj.steps as PipelineStepConfig[],
    parameters,
  };
}

/** Import a recipe (from parseRecipeExport output) for a user. Returns the new id. */
export async function importRecipe(userId: string, recipe: RecipeExport): Promise<{ id: string; name: string }> {
  // The same check as saving one (`recipeStepRoleErrors`): an imported step
  // names a role registered HERE, not a lane or a role of the install it came from.
  const roleErrors = recipeStepRoleErrors(recipe.steps);
  if (roleErrors.length > 0) throw new Error(roleErrors.join(' '));
  const db = getDb();
  // Avoid clobbering an existing same-named recipe for THIS user — suffix on
  // collision. Scope to the user's own names so another user's identically
  // named recipe doesn't force a needless suffix.
  const existing = await db
    .select({ name: pipelineTemplates.name })
    .from(pipelineTemplates)
    .where(eq(pipelineTemplates.userId, userId));
  const taken = new Set(existing.map((r) => r.name));
  let name = recipe.name;
  for (let n = 2; taken.has(name); n++) name = `${recipe.name} (${n})`;

  const [row] = await db
    .insert(pipelineTemplates)
    .values({
      userId,
      name,
      description: recipe.description,
      isPreset: false,
      steps: recipe.steps,
      parameters: recipe.parameters,
    })
    .returning({ id: pipelineTemplates.id, name: pipelineTemplates.name });
  return row;
}

/**
 * Expand a stage's prompt template with context variables.
 */
export function expandPromptTemplate(
  template: string,
  vars: Record<string, string>,
): string {
  let result = template;
  for (const [key, value] of Object.entries(vars)) {
    // Escape regex metachars in the key so dotted keys like `param.foo` match
    // literally (the `.` would otherwise match any char). `$` in the value is
    // escaped so it isn't interpreted as a replacement special. Allow optional
    // whitespace inside the braces (`{{ param.foo }}`) so the runtime accepts
    // the same forms the recipe-param validator (PARAM_REF_RE) recognizes.
    const escapedKey = key.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    result = result.replace(new RegExp(`\\{\\{\\s*${escapedKey}\\s*\\}\\}`, 'g'), () => value);
  }
  return result;
}

/**
 * Build stage configs from a template for a specific pipeline description.
 */
export function buildStagesFromTemplate(
  template: PipelineTemplate,
  description: string,
) {
  return template.stages.map((stage, index) => {
    const roleConfig = getRoleConfig(stage.role);
    return {
      name: stage.name,
      role: stage.role,
      // The stage's DECLARED tools when it has them, the role's set otherwise.
      // These are what the stage worker actually runs with — see the `toolIds`
      // override in `spawnWorker`. Before that they were stored on the stage row
      // and never enforced, so every stage silently ran with its role's full
      // surface and stages did each other's jobs.
      toolIds: stage.toolIds?.length ? stage.toolIds : roleConfig.toolIds,
      systemPrompt: roleConfig.systemPromptTemplate,
      requiresApproval: stage.requiresApproval,
      stageIndex: index,
      promptTemplate: stage.promptTemplate,
      stageType: stage.stageType || 'standard',
      maxRetries: stage.maxRetries ?? 3,
      retryTargetStage: stage.retryTargetStage,
      producesArtifacts: stage.producesArtifacts,
      runsCommands: stage.runsCommands,
      verifyCommand: stage.verifyCommand,
      hostServices: stage.hostServices,
      readOnly: stage.readOnly,
      mechanical: stage.mechanical,
      loopOverPlan: stage.loopOverPlan,
      producesPlan: stage.producesPlan,
      maxPlanItems: stage.maxPlanItems,
      maxParallelItems: stage.maxParallelItems,
      skillIds: stage.skillIds?.length ? stage.skillIds : undefined,
      autoSkills: stage.autoSkills,
      autoApproveUnattended: stage.autoApproveUnattended,
      maxTokens: stage.maxTokens,
    };
  });
}
