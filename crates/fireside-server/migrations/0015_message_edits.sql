-- When a message's author last edited it (Unix seconds); NULL if they never have.
ALTER TABLE messages ADD COLUMN edited_at INTEGER;
