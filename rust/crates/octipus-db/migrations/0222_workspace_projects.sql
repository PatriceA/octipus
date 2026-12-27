-- The owner's instructions for the conversations of a personal workspace.
-- Its settings (revision 1 and up) exist once saved.
CREATE TABLE workspace_projects (
  workspace_id uuid PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
  instructions text NOT NULL DEFAULT '',
  revision integer NOT NULL DEFAULT 1,
  updated_at timestamp with time zone NOT NULL DEFAULT now(),
  CONSTRAINT workspace_projects_instructions_chk CHECK (char_length(instructions) <= 16000)
);
--> statement-breakpoint
-- The folders its work is about. Another table than `workspace_repos`, which
-- the agents' repository tools fill.
CREATE TABLE workspace_project_repos (
  workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  root_path text NOT NULL,
  base_branch text,
  is_default boolean NOT NULL DEFAULT false,
  position integer NOT NULL DEFAULT 0,
  PRIMARY KEY (workspace_id, root_path)
);
--> statement-breakpoint
CREATE UNIQUE INDEX workspace_project_repos_default_uq ON workspace_project_repos (workspace_id) WHERE is_default;
--> statement-breakpoint
-- The instructions a conversation began with: an edit applies to new ones.
CREATE TABLE session_instructions (
  session_id uuid PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  generation text NOT NULL,
  instructions text NOT NULL,
  created_at timestamp with time zone NOT NULL DEFAULT now()
);
