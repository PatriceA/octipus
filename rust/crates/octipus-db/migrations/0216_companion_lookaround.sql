-- Look-around: the owner's switch for it, and the cards it proposed. A new
-- table rather than a Companion option: the options' shape is a contract.
CREATE TABLE companion_lookaround (
 user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
 workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
 enabled boolean NOT NULL DEFAULT false, last_run_at timestamptz, last_error text,
 PRIMARY KEY (user_id, workspace_id)
);
--> statement-breakpoint
CREATE TABLE companion_suggestions (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
 workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
 title text NOT NULL, why text NOT NULL, ask text NOT NULL, link text,
 state text NOT NULL DEFAULT 'open' CHECK (state IN ('open','accepted','dismissed','expired')),
 created_at timestamptz NOT NULL DEFAULT now(), decided_at timestamptz
);
CREATE INDEX companion_suggestions_scope_idx ON companion_suggestions(user_id,workspace_id,state,created_at DESC);
