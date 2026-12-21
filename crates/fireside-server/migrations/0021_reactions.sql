-- Reactions to messages (see fireside_proto::reaction): one row per person and emoji, in the
-- order they were added. `emoji` is a standard emoji as itself, or one of the server's own as its
-- id in decimal, so renaming it keeps its reactions together; `name` is what that one was called
-- at the time, to show once it's deleted.
CREATE TABLE reactions (
    id          INTEGER PRIMARY KEY,
    message_id  INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    uid         TEXT NOT NULL,
    emoji       TEXT NOT NULL,
    name        TEXT,
    UNIQUE (message_id, emoji, uid)
);

-- ADD_REACTIONS (bit 52) is new. Whoever could post can react: @everyone, and any role that
-- grants SEND_MESSAGES (bit 48).
UPDATE roles SET permissions = permissions | 4503599627370496
    WHERE id = 0 OR permissions & 281474976710656 != 0;
