-- Posts made in a room while a turn runs there reach the turn as context (steering S11b).
ALTER TABLE room_modes ADD COLUMN listen_in boolean NOT NULL DEFAULT true;
