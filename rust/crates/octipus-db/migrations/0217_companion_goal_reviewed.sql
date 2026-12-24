-- When the owner last reviewed the goal's results; a run that finished later
-- is ready for review. Null: not since the goal was created.
ALTER TABLE companion_goals ADD COLUMN reviewed_at timestamptz;
