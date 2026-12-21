-- Messages to post later (see fireside_proto::scheduled). Pruning a member deletes theirs. The
-- channel isn't a foreign key: a message for a deleted channel stays, marked failed, so its
-- author finds out.
CREATE TABLE scheduled_messages (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    author_uid  TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    channel_id  INTEGER NOT NULL,
    body        TEXT NOT NULL,
    -- Space-separated UIDs and role ids, as asked; checked when posted.
    pings       TEXT NOT NULL DEFAULT '',
    role_pings  TEXT NOT NULL DEFAULT '',
    -- Unix seconds.
    send_at     INTEGER NOT NULL,
    created_at  INTEGER NOT NULL,
    -- NULL while waiting; otherwise why it wasn't posted (ScheduleFailure::word).
    failure     TEXT
);

CREATE INDEX scheduled_messages_due ON scheduled_messages(send_at) WHERE failure IS NULL;
CREATE INDEX scheduled_messages_by_author ON scheduled_messages(author_uid, send_at);
