-- Per-channel permission overrides (see fireside_proto::perms::Overwrite): one row per channel
-- and role, `allow` and `deny` holding u64 permission bits as i64. A role with no row follows its
-- server-wide permissions there.
CREATE TABLE channel_overwrites (
    channel_id  INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    role_id     INTEGER NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
    allow       INTEGER NOT NULL DEFAULT 0,
    deny        INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (channel_id, role_id)
);

-- VIEW_CHANNELS (bit 51) is new. Everyone could see every channel before, so @everyone gets it.
UPDATE roles SET permissions = permissions | 2251799813685248 WHERE id = 0;
