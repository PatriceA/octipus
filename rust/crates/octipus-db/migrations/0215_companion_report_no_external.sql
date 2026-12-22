-- A report filed without external chats (a goal that bars them, or a caller
-- that may not) keeps that decision when quiet hours hold it back.
ALTER TABLE "companion_reports" ADD COLUMN IF NOT EXISTS "no_external" boolean DEFAULT false NOT NULL;
