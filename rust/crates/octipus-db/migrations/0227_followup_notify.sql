-- Tell the user's phones when the turn of this waiting message ended.
ALTER TABLE session_followups ADD COLUMN notify boolean NOT NULL DEFAULT false;
