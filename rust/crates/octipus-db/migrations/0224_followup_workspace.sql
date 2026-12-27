-- The workspace a waiting message was sent from: a command in a chat without a
-- workspace works there.
ALTER TABLE session_followups ADD COLUMN workspace_id uuid REFERENCES workspaces(id) ON DELETE SET NULL;
