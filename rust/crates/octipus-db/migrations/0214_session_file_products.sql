CREATE TABLE session_file_products (
    session_id UUID NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL CHECK (octet_length(path) BETWEEN 1 AND 2000),
    action TEXT NOT NULL,
    first_event_id BIGINT NOT NULL,
    event_id BIGINT NOT NULL,
    PRIMARY KEY (session_id, path)
);
--> statement-breakpoint
CREATE INDEX session_file_products_cursor_idx ON session_file_products (session_id, first_event_id DESC);
--> statement-breakpoint
CREATE FUNCTION record_session_file_product() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO session_file_products (session_id, path, action, first_event_id, event_id)
    SELECT id, NEW.data->>'path', COALESCE(NEW.data->>'action', 'write'), NEW.id, NEW.id
    FROM sessions
    WHERE id = NEW.session_id::uuid
    FOR KEY SHARE
    ON CONFLICT (session_id, path) DO UPDATE
        SET action = EXCLUDED.action, event_id = EXCLUDED.event_id
        WHERE EXCLUDED.event_id > session_file_products.event_id;
    RETURN NEW;
END;
$$;
--> statement-breakpoint
-- Install the trigger before the backfill so concurrent writes cannot be lost.
CREATE TRIGGER record_session_file_product
AFTER INSERT ON agent_events FOR EACH ROW
WHEN (NEW.type = 'action' AND NEW.data->>'type' = 'file_change'
    AND jsonb_typeof(NEW.data->'path') = 'string'
    AND btrim(NEW.data->>'path') <> '' AND octet_length(NEW.data->>'path') <= 2000
    AND NEW.session_id ~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$')
EXECUTE FUNCTION record_session_file_product();
--> statement-breakpoint
INSERT INTO session_file_products (session_id, path, action, first_event_id, event_id)
SELECT DISTINCT ON (s.id, e.data->>'path') s.id, e.data->>'path', COALESCE(e.data->>'action', 'write'), e.id, e.id
FROM agent_events e JOIN sessions s ON s.id::text = e.session_id
WHERE e.type = 'action' AND e.data->>'type' = 'file_change'
    AND jsonb_typeof(e.data->'path') = 'string'
    AND btrim(e.data->>'path') <> '' AND octet_length(e.data->>'path') <= 2000
ORDER BY s.id, e.data->>'path', e.id DESC
ON CONFLICT (session_id, path) DO UPDATE
    SET action = EXCLUDED.action, event_id = EXCLUDED.event_id
    WHERE EXCLUDED.event_id > session_file_products.event_id;
