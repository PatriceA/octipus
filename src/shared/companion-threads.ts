import { z } from 'zod';
import { companionGoalStates } from './companion-supervision';

/** The groups of `GET /api/companion/threads`, in the order they are shown. The server decides. */
export const THREAD_GROUPS = [
  { key: 'needs_you', label: 'Needs you' },
  { key: 'review', label: 'Ready for review' },
  { key: 'working', label: 'Working' },
  { key: 'paused', label: 'Paused' },
  { key: 'idle', label: 'Idle' },
  { key: 'done', label: 'Done' },
] as const;

/** `limit` counts goals, light threads included, and chats separately. */
export const THREADS_LIMIT = { default: 50, max: 200 } as const;

const threadSchema = z.object({
  id: z.string(),
  /** `thread`: a light thread, which its owner marks as done. A goal is done when its criteria are verified. */
  kind: z.enum(['goal', 'thread', 'chat']),
  title: z.string(),
  group: z.enum(['needs_you', 'review', 'working', 'paused', 'idle', 'done']),
  /** Accepted, waiting to start. */
  queued: z.boolean(),
  activity: z.string(),
  /** The session that decided the group; null when the goal itself did, such as a decision it needs. */
  sessionId: z.string().nullable(),
  sessions: z.array(z.object({ id: z.string(), title: z.string() })),
  /** When the last finished run ended. Send it back to mark a goal or thread reviewed, or a thread done. */
  finishedAt: z.string().nullable(),
  updatedAt: z.string(),
});
export type CompanionThread = z.infer<typeof threadSchema>;

export const companionThreadsSchema = z.object({
  observedAt: z.string(),
  threads: z.array(threadSchema),
  total: z.number().int().nonnegative(),
  limit: z.number().int().positive(),
  warnings: z.array(z.string()),
});
export type CompanionThreads = z.infer<typeof companionThreadsSchema>;

/** `POST /api/companion/threads`: the light thread a request key stands for. */
export const startedThreadSchema = z.object({ id: z.string(), sessionId: z.string(), title: z.string(), state: z.enum(companionGoalStates) });
export type StartedThread = z.infer<typeof startedThreadSchema>;

/** `GET /api/me/needs-you`: the threads of every personal workspace that need you, newest first. */
export const needsYouSchema = z.object({
  items: z.array(threadSchema.extend({ workspaceId: z.string() })),
  warnings: z.array(z.string()),
});
export type NeedsYouItem = z.infer<typeof needsYouSchema>['items'][number];
