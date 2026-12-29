-- Read-only links to one chat session, for people without an account (plan
-- item E3, docs/GUEST-LINKS.md). Only the SHA-256 of a link's token is kept,
-- and a link goes with its session and with its owner.
CREATE TABLE session_guest_links (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  session_id uuid NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  token_hash text NOT NULL UNIQUE,
  expires_at timestamptz NOT NULL,
  revoked_at timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  last_read_at timestamptz
);
--> statement-breakpoint
CREATE INDEX session_guest_links_session_idx ON session_guest_links (session_id);
--> statement-breakpoint
-- What guests wrote and the session's owner has not yet sent or dismissed. A
-- row is deleted by either; nothing here has reached a model.
CREATE TABLE session_guest_messages (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  link_id uuid NOT NULL REFERENCES session_guest_links(id) ON DELETE CASCADE,
  session_id uuid NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  content text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
--> statement-breakpoint
CREATE INDEX session_guest_messages_session_idx ON session_guest_messages (session_id, created_at);
--> statement-breakpoint
CREATE INDEX session_guest_messages_link_idx ON session_guest_messages (link_id);
