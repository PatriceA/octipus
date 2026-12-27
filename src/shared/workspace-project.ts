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

/** `GET /api/me/workspaces/{id}/project`; revision 0 when nothing was saved yet. */
export const workspaceProjectSchema = z.object({
  workspaceId: z.string(),
  instructions: z.string(),
  revision: z.number().int().nonnegative(),
  updatedAt: z.string().nullable(),
  repos: z.array(repoSchema),
});
export type WorkspaceProject = z.infer<typeof workspaceProjectSchema>;

/** Edits not saved yet: only the parts that were changed, and the revision they were made on. */
export const workspaceProjectDraftSchema = z.object({
  revision: z.number().int().nonnegative(),
  instructions: z.string().optional(),
  repos: z.array(repoSchema).optional(),
});
export type WorkspaceProjectDraft = z.infer<typeof workspaceProjectDraftSchema>;

/** What a save sends: the changed parts, so it never touches the others. */
export function workspaceProjectUpdate({ revision, instructions, repos }: WorkspaceProjectDraft) {
  return {
    expectedRevision: revision,
    ...(instructions === undefined ? {} : { instructions }),
    ...(repos === undefined ? {} : { repos: repos.map(({ rootPath, baseBranch, isDefault }) => ({ rootPath, baseBranch: baseBranch?.trim() || null, isDefault })) }),
  };
}

const saved = (repos: WorkspaceRepo[]) => JSON.stringify(workspaceProjectUpdate({ revision: 0, repos }).repos);

/** The parts of a draft that differ from what is saved; null when none does. */
export function unsavedParts(draft: WorkspaceProjectDraft | null, project: WorkspaceProject): WorkspaceProjectDraft | null {
  if (!draft) return null;
  const instructions = draft.instructions === project.instructions ? undefined : draft.instructions;
  const repos = draft.repos && saved(draft.repos) === saved(project.repos) ? undefined : draft.repos;
  if (instructions === undefined && repos === undefined) return null;
  return { revision: draft.revision, ...(instructions === undefined ? {} : { instructions }), ...(repos === undefined ? {} : { repos }) };
}
