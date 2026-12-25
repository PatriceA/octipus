/** A row of the `notifications` table as the API returns it. */
export interface Notification {
  id: string;
  type: string;
  title: string;
  body?: string | null;
  metadata?: Record<string, unknown> | null;
  /** Where it happened; null when that is no workspace the user can open. */
  workspaceId?: string | null;
  workspaceName?: string | null;
  read: boolean;
  createdAt: string;
}
