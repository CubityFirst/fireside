-- When a ban was made and by whom, for the ban list. NULL for bans from before this, which stay as
-- they are. `ban_reason` still says whether someone is banned; it's empty if no reason was given.
-- The nickname is the banner's at the time, and stays if they're pruned.
ALTER TABLE users ADD COLUMN banned_at INTEGER;
ALTER TABLE users ADD COLUMN banned_by TEXT;
ALTER TABLE users ADD COLUMN banned_by_nickname TEXT;
