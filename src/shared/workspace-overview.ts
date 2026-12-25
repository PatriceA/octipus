import { z } from 'zod';

const workspaceSchema = z.object({
  id: z.string(),
  name: z.string(),
  kind: z.enum(['personal', 'shared']),
  isDefault: z.boolean(),
});

/**
 * `GET /api/me/workspaces/overview`. The counts are the sizes of the groups of
 * `GET /api/companion/threads` in that workspace; `null` for a shared space,
 * which has no threads.
 */
export const workspaceOverviewSchema = z.object({
  workspaces: z.array(workspaceSchema.extend({
    needsYou: z.number().int().nonnegative().nullable(),
    working: z.number().int().nonnegative().nullable(),
    lastActivity: z.string().nullable(),
  })),
  warnings: z.array(z.string()),
});
export type WorkspaceOverview = z.infer<typeof workspaceOverviewSchema>;

/** `GET /api/me/sessions/{id}/workspace`. */
export const sessionWorkspaceSchema = z.object({
  sessionId: z.string(),
  sessionKind: z.string(),
  workspace: workspaceSchema,
});
