-- Facts are primary records. The vector is an optional search accelerator.
ALTER TABLE memories ALTER COLUMN embedding DROP NOT NULL;
