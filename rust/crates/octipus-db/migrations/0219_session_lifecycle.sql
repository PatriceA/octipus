-- A session the owner set aside: snoozed until a time, or settled (done with
-- it). A new message ends settled; a snooze ends at its time.
ALTER TABLE sessions ADD COLUMN snoozed_until timestamptz;
--> statement-breakpoint
ALTER TABLE sessions ADD COLUMN settled_at timestamptz;
--> statement-breakpoint
CREATE FUNCTION unsettle_session() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  NEW.settled_at = NULL;
  RETURN NEW;
END $$;
--> statement-breakpoint
CREATE TRIGGER sessions_unsettle BEFORE UPDATE OF message_count ON sessions
  FOR EACH ROW WHEN (NEW.message_count > OLD.message_count) EXECUTE FUNCTION unsettle_session();
