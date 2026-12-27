-- The secret link to a user's calendar feed (/api/feeds/calendar/<token>.ics).
-- One per user; only the token's SHA-256 is kept.
CREATE TABLE calendar_feeds (
  user_id uuid PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
  token_hash text NOT NULL UNIQUE,
  created_at timestamptz NOT NULL DEFAULT now(),
  last_read_at timestamptz
);
