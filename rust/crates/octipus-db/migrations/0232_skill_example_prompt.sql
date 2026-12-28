-- A SKILL.md's `example-prompt`, which "Try skill" writes into a new chat.
ALTER TABLE "skills" ADD COLUMN IF NOT EXISTS "example_prompt" text;
