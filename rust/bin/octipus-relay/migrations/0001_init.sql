-- The relay's whole schema (docs/RELAY.md). Later phases add code, not tables.

CREATE TABLE instances (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    name text NOT NULL,
    -- SHA-256 of the bearer token; the token itself is shown once.
    token_hash bytea NOT NULL UNIQUE,
    created_at timestamptz NOT NULL DEFAULT now(),
    disabled_at timestamptz,
    last_poll_at timestamptz,
    -- Last queue seq handed out; taken under this row's lock, so an
    -- instance's rows commit in seq order and `after` never skips one.
    next_seq bigint NOT NULL DEFAULT 0,
    -- Overrides of the defaults in code, e.g. {"queue_depth": 1000}.
    limits jsonb NOT NULL DEFAULT '{}'
);

CREATE TABLE invites (
    code_hash bytea PRIMARY KEY,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    -- `used_at` marks the invite spent even after its instance is deleted.
    used_at timestamptz,
    used_by_instance uuid REFERENCES instances (id) ON DELETE SET NULL
);

-- Who gets which inbound traffic: kind telegram_chat, slack_team or ingress.
CREATE TABLE routes (
    kind text NOT NULL,
    key text NOT NULL,
    instance_id uuid NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (kind, key)
);
CREATE INDEX routes_instance ON routes (instance_id);

-- One-use chat link tokens.
CREATE TABLE pending_links (
    token_hash bytea PRIMARY KEY,
    instance_id uuid NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
    kind text NOT NULL,
    expires_at timestamptz NOT NULL
);

-- Everything waiting for an instance; deleted on acknowledgement, swept after 24 h.
CREATE TABLE queue (
    id bigserial PRIMARY KEY,
    instance_id uuid NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
    -- The instance's cursor: polled and acknowledged by seq, not id.
    seq bigint NOT NULL,
    kind text NOT NULL,
    body bytea NOT NULL,
    -- Built by the relay as JSON; otherwise raw bytes, handed out as base64.
    is_json boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    reply_to text,
    UNIQUE (instance_id, seq)
);
CREATE INDEX queue_created ON queue (created_at);

-- Wakes the instance's long poll (`LISTEN relay_queue`, payload = instance id)
-- whoever inserts the row.
CREATE FUNCTION queue_notify() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('relay_queue', NEW.instance_id::text);
    RETURN NEW;
END $$;
CREATE TRIGGER queue_notify AFTER INSERT ON queue
    FOR EACH ROW EXECUTE FUNCTION queue_notify();

-- Synchronous answers for ingress requests that need one. No foreign key to
-- `queue`: the queue row is acknowledged before or after the answer arrives.
CREATE TABLE replies (
    queue_id bigint PRIMARY KEY,
    instance_id uuid NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
    status integer NOT NULL,
    headers jsonb NOT NULL DEFAULT '{}',
    body bytea NOT NULL DEFAULT '',
    created_at timestamptz NOT NULL DEFAULT now()
);
