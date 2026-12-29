-- Guest links (ecosystem plan E3): a read-only link to one chat, at
-- /guest/<token>, ending after at most 24 hours. Only the token's SHA-256 is
-- kept. A guest's message waits here for the owner to send it on or dismiss
-- it; it never reaches the agent on its own.
CREATE TABLE session_guest_links (
  id uuid PRIMARY KEY DEFAULT uuid_generate_v4(),
  session_id uuid NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  created_by uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  token_hash text NOT NULL UNIQUE,
  created_at timestamptz NOT NULL DEFAULT now(),
  expires_at timestamptz NOT NULL,
  revoked_at timestamptz,
  last_read_at timestamptz
);
--> statement-breakpoint
CREATE INDEX session_guest_links_session ON session_guest_links (session_id);
--> statement-breakpoint
CREATE TABLE session_guest_messages (
  id uuid PRIMARY KEY DEFAULT uuid_generate_v4(),
  link_id uuid NOT NULL REFERENCES session_guest_links(id) ON DELETE CASCADE,
  session_id uuid NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  guest_name text NOT NULL,
  content text NOT NULL,
  status text NOT NULL DEFAULT 'waiting'
    CHECK (status IN ('waiting', 'sent', 'dismissed')),
  created_at timestamptz NOT NULL DEFAULT now(),
  decided_at timestamptz
);
--> statement-breakpoint
CREATE INDEX session_guest_messages_waiting ON session_guest_messages (session_id, created_at)
  WHERE status = 'waiting';
--> statement-breakpoint
CREATE INDEX session_guest_messages_link ON session_guest_messages (link_id);
