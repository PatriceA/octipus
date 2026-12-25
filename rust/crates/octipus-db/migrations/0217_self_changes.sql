CREATE TABLE "self_changes" (
	"id" uuid PRIMARY KEY DEFAULT gen_random_uuid() NOT NULL,
	"user_id" uuid NOT NULL REFERENCES "users"("id") ON DELETE CASCADE,
	"session_id" uuid NOT NULL REFERENCES "sessions"("id") ON DELETE CASCADE,
	"kind" text NOT NULL CHECK ("kind" IN ('memory_added', 'memory_replaced', 'memory_forgotten', 'instruction_saved', 'instruction_retired', 'persona', 'skill')),
	"summary" text NOT NULL,
	"target_id" text NOT NULL,
	"detail" jsonb DEFAULT '{}'::jsonb NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"undone_at" timestamp with time zone
);
--> statement-breakpoint
CREATE INDEX "self_changes_session_idx" ON "self_changes" ("session_id", "created_at");
