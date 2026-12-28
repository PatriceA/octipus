import { z } from 'zod';

/** `GET /api/me/workspaces/{id}/deletion`: what deleting the workspace does. */
export const workspaceDeletionSchema = z.object({
  workspaceId: z.string(),
  name: z.string(),
  /** Stands for what is shown here; the server deletes nothing else than what was agreed to. */
  digest: z.string(),
  /** What is deleted, without zeros. A newer server may name kinds this page does not know. */
  counts: z.array(z.object({ kind: z.string(), count: z.number().int().positive() })),
  /** `complete: false`: not every file was looked at, so `stays` may lack a repository. */
  files: z.object({ count: z.number().int().nonnegative(), bytes: z.number().nonnegative(), complete: z.boolean() }),
  stays: z.array(z.object({ kind: z.string(), label: z.string().optional(), count: z.number().int().positive().optional() })),
  running: z.object({
    chats: z.number().int().nonnegative(),
    agents: z.number().int().nonnegative(),
    pipelines: z.number().int().nonnegative(),
    jobs: z.number().int().nonnegative(),
    scans: z.number().int().nonnegative(),
    companion: z.boolean(),
  }),
});
export type WorkspaceDeletion = z.infer<typeof workspaceDeletionSchema>;

/**
 * How far a deletion is that was agreed to. `stopping` can still end with the
 * workspace as before; from `cleaning` on it is deleted, and `left` names
 * what could not be removed, is on a disk that is not there or is used by
 * something else by now: paths, `Settings: …`, how many more there are, and
 * that looking for late entries failed.
 */
export const deletionProgressSchema = z.object({
  workspaceId: z.string(),
  name: z.string(),
  state: z.enum(['stopping', 'deleting', 'cleaning', 'done']),
  left: z.array(z.string()),
  /** Several tries failed, or it was given up. */
  failing: z.boolean(),
});
export type DeletionProgress = z.infer<typeof deletionProgressSchema>;

/** What the deletion route answers: how far it is, or what it would do. */
export const deletionAnswerSchema = z.union([deletionProgressSchema, workspaceDeletionSchema]);

/** The user's deletions of the last 30 days, in `GET /api/me/workspaces`. */
export const deletionsSchema = z.object({ deletions: z.array(deletionProgressSchema).default([]) });

/** Whether the workspace is gone for good. */
export const isDeleted = ({ state }: Pick<DeletionProgress, 'state'>): boolean => state === 'cleaning' || state === 'done';

/** Whether `typed` is the name as the server compares it: exactly, without the spaces around it. */
export const isWorkspaceName = (typed: string, name: string): boolean => typed.trim() !== '' && typed.trim() === name.trim();
