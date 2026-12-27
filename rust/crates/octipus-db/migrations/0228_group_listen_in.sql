-- Messages posted in a thread while a turn runs there reach the turn as context (steering S11).
ALTER TABLE group_channels ADD COLUMN listen_in boolean NOT NULL DEFAULT true;
