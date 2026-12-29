-- Relay-wide state: the Telegram getUpdates offset (key telegram_offset), so
-- a restart neither replays nor skips updates.
CREATE TABLE kv (
    key text PRIMARY KEY,
    value text NOT NULL
);
