-- The pull requests a session is about: opened by its agents, or linked by its
-- owner. A merge settles the session (`merge_applied_at`: once per link), but
-- not one older than the link or than the owner's last return (`returned_at`).
CREATE TABLE session_pull_requests (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  session_id uuid NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  repo text NOT NULL,
  number integer NOT NULL,
  source text NOT NULL,
  state text NOT NULL DEFAULT 'open',
  title text,
  head_sha text,
  checked_at timestamp with time zone,
  check_error text,
  next_check_at timestamp with time zone NOT NULL DEFAULT now(),
  merged_at timestamp with time zone,
  returned_at timestamp with time zone,
  merge_applied_at timestamp with time zone,
  merge_outcome text,
  created_at timestamp with time zone NOT NULL DEFAULT now(),
  CONSTRAINT session_pull_requests_source_chk CHECK (source IN ('agent', 'user')),
  CONSTRAINT session_pull_requests_state_chk CHECK (state IN ('open', 'merged', 'closed')),
  CONSTRAINT session_pull_requests_outcome_chk CHECK (merge_outcome IN ('settled', 'kept', 'earlier'))
);
--> statement-breakpoint
CREATE UNIQUE INDEX session_pull_requests_uq ON session_pull_requests (session_id, lower(repo), number);
--> statement-breakpoint
CREATE INDEX session_pull_requests_due_idx ON session_pull_requests (next_check_at) WHERE state <> 'merged';
--> statement-breakpoint
-- What a settling session does besides, per personal workspace. Off until the
-- owner turns it on.
CREATE TABLE workspace_settle_actions (
  workspace_id uuid PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
  clean_worktrees boolean NOT NULL DEFAULT false,
  stop_processes boolean NOT NULL DEFAULT false,
  updated_at timestamp with time zone NOT NULL DEFAULT now()
);
--> statement-breakpoint
-- What those actions did, for the owner to read.
CREATE TABLE session_settle_log (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  session_id uuid NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  action text NOT NULL,
  outcome text NOT NULL,
  detail text NOT NULL,
  created_at timestamp with time zone NOT NULL DEFAULT now(),
  CONSTRAINT session_settle_log_action_chk CHECK (action IN ('clean_worktrees', 'stop_processes')),
  CONSTRAINT session_settle_log_outcome_chk CHECK (outcome IN ('done', 'skipped', 'failed'))
);
--> statement-breakpoint
CREATE INDEX session_settle_log_session_idx ON session_settle_log (session_id, created_at);
