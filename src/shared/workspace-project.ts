import { z } from 'zod';

/** What the server accepts in `PUT /api/me/workspaces/{id}/project`. */
export const WORKSPACE_PROJECT_LIMITS = { instructions: 16_000, repos: 50 } as const;

const repoSchema = z.object({
  /** The folder, links resolved. */
  rootPath: z.string(),
  name: z.string(),
  baseBranch: z.string().nullable(),
  /** New conversations start here; at most one has it. */
  isDefault: z.boolean(),
  available: z.boolean(),
  /** Why it is not available. */
  reason: z.string().nullable(),
});
export type WorkspaceRepo = z.infer<typeof repoSchema>;

const slotSchema = z.enum(['primary', 'backup', 'executor']);

const modelSchema = z.object({
  /** For a topic, or for one role in every topic. */
  scope: z.enum(['topic', 'role']),
  name: z.string(),
  /** A role has a primary only. */
  slot: slotSchema,
  modelName: z.string(),
  available: z.boolean(),
  /** Why it is not available. */
  reason: z.string().nullable(),
});
/** A model this workspace uses instead of the general setting. */
export type WorkspaceModel = z.infer<typeof modelSchema>;

/** `GET /api/me/workspaces/{id}/model-options`: the general settings, the roles, and the models to choose from. */
export const workspaceModelOptionsSchema = z.object({
  topics: z.array(z.object({
    topic: z.string(),
    label: z.string(),
    primary: z.string().nullable(),
    backup: z.string().nullable(),
    executor: z.string().nullable(),
    /** The ones that have an effect here, so the ones to choose. */
    slots: z.array(slotSchema),
  })),
  roles: z.array(z.object({ role: z.string(), topic: z.string() })),
  models: z.array(z.object({ name: z.string(), modelId: z.string(), provider: z.string() })),
});
export type WorkspaceModelOptions = z.infer<typeof workspaceModelOptionsSchema>;

/** `GET /api/me/workspaces/{id}/project`; revision 0 when nothing was saved yet. */
export const workspaceProjectSchema = z.object({
  workspaceId: z.string(),
  instructions: z.string(),
  revision: z.number().int().nonnegative(),
  updatedAt: z.string().nullable(),
  repos: z.array(repoSchema),
  models: z.array(modelSchema),
});
export type WorkspaceProject = z.infer<typeof workspaceProjectSchema>;

/** Edits not saved yet: only the parts that were changed, and the revision they were made on. */
export const workspaceProjectDraftSchema = z.object({
  revision: z.number().int().nonnegative(),
  instructions: z.string().optional(),
  repos: z.array(repoSchema).optional(),
  models: z.array(modelSchema).optional(),
});
export type WorkspaceProjectDraft = z.infer<typeof workspaceProjectDraftSchema>;

/** What a save sends: the changed parts, so it never touches the others. */
export function workspaceProjectUpdate({ revision, instructions, repos, models }: WorkspaceProjectDraft) {
  return {
    expectedRevision: revision,
    ...(instructions === undefined ? {} : { instructions }),
    ...(repos === undefined ? {} : { repos: repos.map(({ rootPath, baseBranch, isDefault }) => ({ rootPath, baseBranch: baseBranch?.trim() || null, isDefault })) }),
    ...(models === undefined ? {} : { models: models.map(({ scope, name, slot, modelName }) => ({ scope, name, slot, modelName })) }),
  };
}

const saved = (repos: WorkspaceRepo[]) => JSON.stringify(workspaceProjectUpdate({ revision: 0, repos }).repos);

/** Without an order: choosing a model back and forth is no change. */
const savedModels = (models: WorkspaceModel[]) =>
  JSON.stringify(models.map(({ scope, name, slot, modelName }) => JSON.stringify([scope, name, slot, modelName])).sort());

/** The parts of a draft that differ from what is saved; null when none does. */
export function unsavedParts(draft: WorkspaceProjectDraft | null, project: WorkspaceProject): WorkspaceProjectDraft | null {
  if (!draft) return null;
  const instructions = draft.instructions === project.instructions ? undefined : draft.instructions;
  const repos = draft.repos && saved(draft.repos) === saved(project.repos) ? undefined : draft.repos;
  const models = draft.models && savedModels(draft.models) === savedModels(project.models) ? undefined : draft.models;
  if (instructions === undefined && repos === undefined && models === undefined) return null;
  return { revision: draft.revision, ...(instructions === undefined ? {} : { instructions }), ...(repos === undefined ? {} : { repos }), ...(models === undefined ? {} : { models }) };
}
