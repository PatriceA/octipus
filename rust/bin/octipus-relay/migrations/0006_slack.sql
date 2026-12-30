-- Linked Slack workspaces (docs/RELAY.md, "Slack"): the route from a team to
-- its install (one workspace per install and one install per workspace) and
-- the team's bot token, AES-256-GCM-encrypted with SLACK_TOKEN_KEY_FILE
-- (12-byte nonce, then ciphertext and tag; the team id is the associated data).
CREATE TABLE slack_teams (
    team_id text PRIMARY KEY,
    instance_id uuid NOT NULL UNIQUE REFERENCES instances (id) ON DELETE CASCADE,
    team_name text,
    bot_token bytea NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
