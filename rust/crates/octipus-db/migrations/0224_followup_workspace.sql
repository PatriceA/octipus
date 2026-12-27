-- The workspace a waiting message was sent from: a command in a chat without a
-- workspace works there. No reference: the id stays when the workspace is
-- deleted meanwhile, so the command is refused and not run anywhere else.
ALTER TABLE session_followups ADD COLUMN workspace_id uuid;
