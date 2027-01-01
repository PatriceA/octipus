-- Skills for one workspace, as memories have. A skill without a workspace
-- applies to everything; the owner's own can name one of theirs. A shared or
-- built-in skill never has one: "always on" can be set for one workspace.
ALTER TABLE skills ADD COLUMN workspace_id uuid REFERENCES workspaces(id) ON DELETE CASCADE;
--> statement-breakpoint
ALTER TABLE skills ADD CONSTRAINT skills_workspace_check
  CHECK (workspace_id IS NULL OR (NOT is_system AND org_id IS NULL));
--> statement-breakpoint
CREATE INDEX skills_workspace_idx ON skills (workspace_id) WHERE workspace_id IS NOT NULL;
--> statement-breakpoint
-- The workspace whose work a proposed skill was learned from.
ALTER TABLE skill_proposals ADD COLUMN workspace_id uuid REFERENCES workspaces(id) ON DELETE CASCADE;
--> statement-breakpoint
CREATE INDEX skill_proposals_workspace_idx ON skill_proposals (workspace_id) WHERE workspace_id IS NOT NULL;
--> statement-breakpoint
-- Choices of skills that were deleted, or that their user lost with an
-- organization, stayed behind so far. A mounted skill (external:…) has no row
-- here and can come back.
DELETE FROM skill_selections c WHERE c.skill_id NOT LIKE 'external:%' AND NOT EXISTS (
  SELECT 1 FROM skills s WHERE s.id = c.skill_id
    AND (s.is_system OR s.user_id::text = c.user_id OR s.org_id IN
         (SELECT m.org_id FROM org_members m WHERE m.user_id::text = c.user_id)));
--> statement-breakpoint
-- "Always on" for one workspace: the scope 'workspace:<id>'.
ALTER TABLE skill_selections ADD COLUMN workspace_id uuid REFERENCES workspaces(id) ON DELETE CASCADE;
--> statement-breakpoint
ALTER TABLE skill_selections DROP CONSTRAINT skill_selections_check;
--> statement-breakpoint
ALTER TABLE skill_selections ADD CONSTRAINT skill_selections_check CHECK (
  CASE WHEN workspace_id IS NOT NULL THEN scope = 'workspace:' || workspace_id::text AND mode = 'always'
       WHEN scope = '' THEN mode = 'always'
       ELSE scope NOT LIKE 'workspace:%' AND mode IN ('automatic', 'session') END);
--> statement-breakpoint
CREATE INDEX skill_selections_workspace_idx ON skill_selections (workspace_id) WHERE workspace_id IS NOT NULL;
--> statement-breakpoint
-- Since when a chosen skill is missing, once its user has been told.
ALTER TABLE skill_selections ADD COLUMN missing_since timestamptz;
