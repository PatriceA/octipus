-- Messages waiting for their session's turn (steering v2, S5). A row is
-- written before the message waits, so a restart neither loses nor repeats
-- it: `pending` rows run again in `position` order, a `dispatching` row
-- becomes `interrupted` and is shown, never replayed. `held_until` is an
-- edit in progress: the message does not start before it is saved, given up
-- or lapses.
CREATE TABLE session_followups (
  id uuid PRIMARY KEY DEFAULT uuid_generate_v4(),
  session_id uuid NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  owner_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  content text NOT NULL,
  has_files boolean NOT NULL DEFAULT false,
  file_refs jsonb NOT NULL DEFAULT '[]'::jsonb,
  mode text NOT NULL DEFAULT 'auto',
  turn_id text,
  spoken boolean NOT NULL DEFAULT false,
  output_mode text,
  source text NOT NULL,
  position bigint NOT NULL,
  status text NOT NULL DEFAULT 'pending'
    CHECK (status IN ('pending', 'dispatching', 'dispatched', 'cancelled', 'interrupted')),
  held_until timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);
--> statement-breakpoint
CREATE INDEX session_followups_waiting ON session_followups (session_id, owner_id, position)
  WHERE status IN ('pending', 'dispatching', 'interrupted');
