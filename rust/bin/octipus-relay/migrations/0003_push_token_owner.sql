-- Which instance may push to a device token (docs/RELAY.md, "Mobile pushes"):
-- the first one that pushes to it, until FCM reports it unregistered or it is
-- idle for 30 days. Stores the token's SHA-256, never the token.
CREATE TABLE push_token_owner (
    token_sha256 bytea PRIMARY KEY,
    instance_id uuid NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
    seen_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX push_token_owner_instance ON push_token_owner (instance_id);
