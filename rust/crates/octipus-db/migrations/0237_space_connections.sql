-- MCP servers that members of a shared space may use through this install.
-- Command, address and login are one encrypted row of the vault (scope
-- 'space', name 'connection:<id>'), never here.
-- `set_up_by` answers for what the connection runs or reaches: it only works
-- while that person is an administrator and an owner of the space.
-- `revision` rises when a running connection has to be opened afresh.
CREATE TABLE space_connections (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  name text NOT NULL,
  transport text NOT NULL,
  protection_level smallint NOT NULL,
  call_timeout_seconds integer NOT NULL DEFAULT 60,
  revision integer NOT NULL DEFAULT 1,
  set_up_by uuid REFERENCES users(id) ON DELETE SET NULL,
  paused_at timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now(),
  CONSTRAINT space_connections_transport_chk CHECK (transport IN ('stdio', 'http')),
  CONSTRAINT space_connections_level_chk CHECK (protection_level BETWEEN 1 AND 4),
  CONSTRAINT space_connections_timeout_chk CHECK (call_timeout_seconds BETWEEN 5 AND 600)
);
--> statement-breakpoint
CREATE UNIQUE INDEX space_connections_name_idx ON space_connections (workspace_id, lower(name));
--> statement-breakpoint
-- The tools an owner released for reading. A tool without a row is blocked.
-- `hash` covers what the owner saw (`definition`): when the server offers
-- something else under the name, the tool is blocked again.
CREATE TABLE space_connection_tools (
  connection_id uuid NOT NULL REFERENCES space_connections(id) ON DELETE CASCADE,
  workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  name text NOT NULL,
  hash text NOT NULL,
  definition jsonb NOT NULL,
  released_by uuid REFERENCES users(id) ON DELETE SET NULL,
  released_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (connection_id, name)
);
--> statement-breakpoint
CREATE INDEX space_connection_tools_workspace_idx ON space_connection_tools (workspace_id);
