-- Relay-wide state: the Telegram getUpdates offset (key telegram_offset), so
-- a restart neither replays nor skips updates.
CREATE TABLE kv (
    key text PRIMARY KEY,
    value text NOT NULL
);

-- Who asked for a link (the install's account name), shown to the chat
-- before it confirms.
ALTER TABLE pending_links ADD COLUMN account text;
