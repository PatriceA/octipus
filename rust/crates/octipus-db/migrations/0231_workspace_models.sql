-- The models a personal workspace sets for its own work, per topic lane and
-- per role. No row means the general setting.
-- No foreign key on the model: one that is removed keeps its name here, so its
-- turns can say what is missing instead of silently using another.
CREATE TABLE workspace_models (
  workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  scope text NOT NULL,
  name text NOT NULL,
  slot text NOT NULL,
  model_name text NOT NULL,
  PRIMARY KEY (workspace_id, scope, name, slot),
  CONSTRAINT workspace_models_scope_chk CHECK (scope IN ('topic', 'role')),
  CONSTRAINT workspace_models_slot_chk CHECK (slot IN ('primary', 'backup', 'executor')),
  CONSTRAINT workspace_models_role_chk CHECK (scope = 'topic' OR slot = 'primary')
);
