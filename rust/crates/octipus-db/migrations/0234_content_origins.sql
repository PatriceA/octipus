-- Which conversations a stored text came from, and the level they had.
--
-- A deleted conversation leaves its id and its protection level behind, so that
-- what was learned or written in it keeps following that level, and an ordinary
-- conversation does not turn its notes into unclassified ones.
CREATE TABLE deleted_session_levels (
  session_id uuid PRIMARY KEY,
  protection_level smallint NOT NULL,
  deleted_at timestamptz NOT NULL DEFAULT now()
);
--> statement-breakpoint
CREATE FUNCTION keep_deleted_session_level() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO deleted_session_levels (session_id, protection_level)
  VALUES (OLD.id, greatest(OLD.protection_level, 1))
  ON CONFLICT (session_id) DO UPDATE
    SET protection_level = greatest(deleted_session_levels.protection_level, EXCLUDED.protection_level);
  RETURN NULL;
END
$$;
--> statement-breakpoint
CREATE TRIGGER sessions_keep_level AFTER DELETE ON sessions
  FOR EACH ROW EXECUTE FUNCTION keep_deleted_session_level();
--> statement-breakpoint
-- `written_in`: the conversations the text came from. `written_level`: the
-- highest level of what else went into it; NULL when nothing did.
ALTER TABLE notes
  ADD COLUMN written_in uuid[] NOT NULL DEFAULT '{}',
  ADD COLUMN written_level smallint;
--> statement-breakpoint
ALTER TABLE skill_proposals
  ADD COLUMN written_in uuid[] NOT NULL DEFAULT '{}',
  ADD COLUMN written_level smallint;
--> statement-breakpoint
-- Agents are removed after their retention time: keep their conversation now.
UPDATE notes n SET written_in = ARRAY[a.session_id]
  FROM agents a WHERE a.id = n.created_by_agent_id;
--> statement-breakpoint
-- Of an agent that is gone already, nobody knows the conversation: unclear.
UPDATE notes n SET written_level = 4
 WHERE n.created_by_agent_id <> '' AND n.written_in = '{}';
--> statement-breakpoint
-- Proposals whose every reference names a conversation.
UPDATE skill_proposals p SET written_in = r.sessions
  FROM (
    SELECT q.id, array_agg(DISTINCT coalesce(t.root_session_id, s.session_id)) AS sessions
      FROM skill_proposals q
      CROSS JOIN LATERAL jsonb_array_elements_text(
        CASE jsonb_typeof(q.source_refs) WHEN 'array' THEN q.source_refs ELSE '[]' END) AS ref
      LEFT JOIN trajectory_runs t ON ref = 'trajectory:' || t.id::text
      CROSS JOIN LATERAL (SELECT substring(ref from
        '(?:^|:)session:([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$')::uuid AS session_id) s
     GROUP BY q.id
    HAVING bool_and(coalesce(t.root_session_id, s.session_id) IS NOT NULL)
  ) r
 WHERE r.id = p.id;
