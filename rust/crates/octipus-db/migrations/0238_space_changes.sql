-- Changes that agents propose for the outside systems of a shared space. An
-- owner or editor approves one, then the server makes exactly the stored calls.
-- `endpoint_revision` rises when a connection gets another program, address or
-- login: what was proposed for the old one is not sent to the new one.
ALTER TABLE space_connections
  ADD COLUMN endpoint_revision integer NOT NULL DEFAULT 1,
  ADD COLUMN change_ttl_hours integer NOT NULL DEFAULT 168,
  ADD CONSTRAINT space_connections_change_ttl_chk CHECK (change_ttl_hours BETWEEN 1 AND 720);
--> statement-breakpoint
-- `propose`: agents may only file a change. `check_tool` reads the entry that
-- such a change is about; `check_arguments` maps its arguments to those of the
-- changing tool.
ALTER TABLE space_connection_tools
  ADD COLUMN mode text NOT NULL DEFAULT 'read',
  ADD COLUMN check_tool text,
  ADD COLUMN check_arguments jsonb,
  ADD CONSTRAINT space_connection_tools_mode_chk CHECK (mode IN ('read', 'propose')),
  ADD CONSTRAINT space_connection_tools_check_chk
    CHECK ((check_tool IS NULL) = (check_arguments IS NULL) AND (mode = 'propose' OR check_tool IS NULL));
--> statement-breakpoint
-- `connection_id` and `session_id` have no foreign key: the log outlives both.
-- `replaces` is the number of an earlier change of the space.
CREATE TABLE space_changes (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  number integer NOT NULL,
  connection_id uuid NOT NULL,
  connection_name text NOT NULL,
  endpoint_revision integer NOT NULL,
  protection_level smallint NOT NULL,
  requester_id uuid REFERENCES users(id) ON DELETE SET NULL,
  session_id uuid NOT NULL,
  reason text NOT NULL,
  replaces integer,
  digest text NOT NULL,
  expires_at timestamptz NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  state text NOT NULL DEFAULT 'waiting',
  state_reason text,
  decided_by uuid REFERENCES users(id) ON DELETE SET NULL,
  decided_at timestamptz,
  comment text,
  lease uuid,
  lease_until timestamptz,
  finished_at timestamptz,
  told_at timestamptz,
  resolved_by uuid REFERENCES users(id) ON DELETE SET NULL,
  resolved_at timestamptz,
  happened boolean,
  resolution_note text,
  CONSTRAINT space_changes_state_chk CHECK (state IN ('waiting', 'approved', 'running', 'done', 'failed',
    'unclear', 'stopped', 'rejected', 'returned', 'withdrawn', 'expired'))
);
--> statement-breakpoint
CREATE UNIQUE INDEX space_changes_number_idx ON space_changes (workspace_id, number);
--> statement-breakpoint
-- One at a time per connection. An unclear one holds the others back until a
-- person has looked.
CREATE UNIQUE INDEX space_changes_one_running_idx ON space_changes (connection_id)
  WHERE state = 'running' OR (state = 'unclear' AND resolved_at IS NULL);
--> statement-breakpoint
CREATE INDEX space_changes_open_idx ON space_changes (connection_id, state)
  WHERE state IN ('waiting', 'approved', 'running');
--> statement-breakpoint
CREATE INDEX space_changes_untold_idx ON space_changes (session_id)
  WHERE finished_at IS NOT NULL AND told_at IS NULL;
--> statement-breakpoint
-- `arguments` and `check_arguments` are text, not jsonb, which would rewrite
-- numbers: what was approved is what is sent. `answer_level` is the protection
-- level of `result`: the highest one the connection had during the call.
CREATE TABLE space_change_calls (
  change_id uuid NOT NULL REFERENCES space_changes(id) ON DELETE CASCADE,
  workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  seq integer NOT NULL,
  tool text NOT NULL,
  tool_hash text NOT NULL,
  arguments text NOT NULL,
  check_tool text,
  check_hash text,
  check_arguments text,
  before_text text,
  before_hash text,
  state text NOT NULL DEFAULT 'pending',
  result text,
  answer_level smallint,
  started_at timestamptz,
  finished_at timestamptz,
  PRIMARY KEY (change_id, seq),
  CONSTRAINT space_change_calls_state_chk CHECK (state IN ('pending', 'started', 'done', 'failed', 'unclear'))
);
--> statement-breakpoint
CREATE INDEX space_change_calls_workspace_idx ON space_change_calls (workspace_id);
--> statement-breakpoint
-- What was proposed never changes, and a change only moves forward. A deleted
-- account leaves NULL.
CREATE FUNCTION space_change_guard() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  moving text[] := ARRAY['requester_id', 'state', 'state_reason', 'decided_by', 'decided_at', 'comment', 'lease',
    'lease_until', 'finished_at', 'told_at', 'resolved_by', 'resolved_at', 'happened', 'resolution_note'];
BEGIN
  IF to_jsonb(NEW) - moving IS DISTINCT FROM to_jsonb(OLD) - moving
     OR (NEW.requester_id IS DISTINCT FROM OLD.requester_id AND NEW.requester_id IS NOT NULL)
     OR (OLD.decided_at IS NOT NULL AND (NEW.decided_at, NEW.comment) IS DISTINCT FROM (OLD.decided_at, OLD.comment))
     OR (OLD.decided_at IS NOT NULL AND NEW.decided_by IS DISTINCT FROM OLD.decided_by AND NEW.decided_by IS NOT NULL) THEN
    RAISE EXCEPTION 'The content of a proposed change cannot be changed';
  END IF;
  IF NEW.state <> OLD.state AND NOT (OLD.state || '>' || NEW.state = ANY (ARRAY[
      'waiting>approved', 'waiting>rejected', 'waiting>returned', 'waiting>withdrawn', 'waiting>expired',
      'waiting>stopped', 'approved>running', 'approved>stopped', 'running>approved', 'running>done',
      'running>failed', 'running>unclear', 'running>stopped'])) THEN
    RAISE EXCEPTION 'A change cannot go from % to %', OLD.state, NEW.state;
  END IF;
  RETURN NEW;
END $$;
--> statement-breakpoint
CREATE TRIGGER space_changes_guard BEFORE UPDATE ON space_changes
  FOR EACH ROW EXECUTE FUNCTION space_change_guard();
--> statement-breakpoint
-- A call that was sent is never sent again.
CREATE FUNCTION space_change_call_guard() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  moving text[] := ARRAY['state', 'result', 'answer_level', 'started_at', 'finished_at'];
BEGIN
  IF to_jsonb(NEW) - moving IS DISTINCT FROM to_jsonb(OLD) - moving THEN
    RAISE EXCEPTION 'The content of a proposed change cannot be changed';
  END IF;
  IF NEW.state <> OLD.state AND NOT (OLD.state || '>' || NEW.state = ANY (ARRAY[
      'pending>started', 'started>done', 'started>failed', 'started>unclear'])) THEN
    RAISE EXCEPTION 'A call cannot go from % to %', OLD.state, NEW.state;
  END IF;
  RETURN NEW;
END $$;
--> statement-breakpoint
CREATE TRIGGER space_change_calls_guard BEFORE UPDATE ON space_change_calls
  FOR EACH ROW EXECUTE FUNCTION space_change_call_guard();
