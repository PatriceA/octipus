-- A light thread: a Companion goal without an outcome or acceptance criteria,
-- which its owner marks done. NOT VALID: new writes are checked, an odd old
-- row does not stop the start of the server.
ALTER TABLE companion_goals ADD COLUMN kind text NOT NULL DEFAULT 'goal'
  CONSTRAINT companion_goals_kind_chk CHECK (kind IN ('goal', 'thread'));
--> statement-breakpoint
ALTER TABLE companion_goals ADD CONSTRAINT companion_goals_acceptance_chk
  CHECK (kind = 'thread' OR (outcome <> '' AND acceptance_criteria -> 0 IS NOT NULL)) NOT VALID;
