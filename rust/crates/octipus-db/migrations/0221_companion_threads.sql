-- A light thread: a Companion goal without an outcome or acceptance criteria,
-- which its owner marks done.
ALTER TABLE companion_goals ADD COLUMN kind text NOT NULL DEFAULT 'goal'
  CONSTRAINT companion_goals_kind_chk CHECK (kind IN ('goal', 'thread'));
--> statement-breakpoint
-- The API never saved a goal without an outcome or criteria. Should one exist,
-- it is a thread by this rule, and its owner can make it a goal again. Left as
-- it is, the check below would refuse every later change to it.
UPDATE companion_goals SET kind = 'thread'
  WHERE outcome = '' OR acceptance_criteria -> 0 IS NULL;
--> statement-breakpoint
ALTER TABLE companion_goals ADD CONSTRAINT companion_goals_acceptance_chk
  CHECK (kind = 'thread' OR (outcome <> '' AND acceptance_criteria -> 0 IS NOT NULL));
