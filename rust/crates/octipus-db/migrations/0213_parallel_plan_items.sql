-- Parallel plan-item lanes (docs/plans/parallel-pipeline-requirements.md R1–R8).
-- `depends_on`: item ids that must be merged before this item may start.
-- `touches`: repository paths/globs and named resources the item changes;
-- NULL means "touches everything", so the item never runs beside another.
-- `parallel`: the user's override, 'auto' (scheduler decides) or 'serial'.
-- `lane`: the item's lane state while the run schedules it (stage, worktree,
-- queue reason, merge state, saved walker cursor, block).
ALTER TABLE "plan_items" ADD COLUMN IF NOT EXISTS "depends_on" jsonb DEFAULT '[]'::jsonb NOT NULL;
--> statement-breakpoint
ALTER TABLE "plan_items" ADD COLUMN IF NOT EXISTS "touches" jsonb;
--> statement-breakpoint
ALTER TABLE "plan_items" ADD COLUMN IF NOT EXISTS "parallel" text DEFAULT 'auto' NOT NULL;
--> statement-breakpoint
ALTER TABLE "plan_items" ADD COLUMN IF NOT EXISTS "lane" jsonb;
--> statement-breakpoint
-- Per-run lane count. 1 keeps the serial walker exactly as before.
ALTER TABLE "pipelines" ADD COLUMN IF NOT EXISTS "max_parallel_items" integer DEFAULT 1 NOT NULL;
--> statement-breakpoint
-- One run-log row per lane scheduling decision (R7).
ALTER TYPE "run_event_type" ADD VALUE IF NOT EXISTS 'lane';
