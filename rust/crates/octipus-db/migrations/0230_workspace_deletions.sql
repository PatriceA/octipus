-- A workspace its owner has agreed to delete is of the kind 'deleting' until
-- its content is gone: nothing finds it, starts work in it or makes it the
-- default any more.
ALTER TABLE workspaces DROP CONSTRAINT workspaces_kind_chk;
--> statement-breakpoint
ALTER TABLE workspaces ADD CONSTRAINT workspaces_kind_chk CHECK (
  (kind = 'personal' AND user_id IS NOT NULL)
  OR (kind = 'deleting' AND user_id IS NOT NULL AND is_default = false)
  OR (kind = 'shared' AND user_id IS NULL AND is_default = false));
--> statement-breakpoint
ALTER TYPE audit_action ADD VALUE IF NOT EXISTS 'workspace_deleted';
--> statement-breakpoint
-- What the owner agreed to and how far it is. Without foreign keys: the row
-- outlives the workspace, so that a restart finishes the work and a repeated
-- request gets its answer.
CREATE TABLE workspace_deletions (
  workspace_id uuid PRIMARY KEY,
  user_id uuid NOT NULL,
  name text NOT NULL,
  files_dir text NOT NULL,
  state text NOT NULL DEFAULT 'stopping',
  digest text NOT NULL,
  counts jsonb NOT NULL DEFAULT '[]'::jsonb,
  work jsonb NOT NULL DEFAULT '{}'::jsonb,
  attempts integer NOT NULL DEFAULT 0,
  last_error text,
  created_at timestamp with time zone NOT NULL DEFAULT now(),
  files_at timestamp with time zone,
  tried_at timestamp with time zone,
  finished_at timestamp with time zone,
  CONSTRAINT workspace_deletions_state_chk CHECK (state IN ('stopping', 'purging', 'files', 'done'))
);
