-- Send times in milliseconds, unique and increasing within each channel, so IRC clients can page
-- through history by timestamp (draft/chathistory) without losing messages sent in the same
-- second. New messages get one a millisecond after the channel's latest if the clock says
-- otherwise. Older messages get their second plus their place within it.
ALTER TABLE messages ADD COLUMN sent_ms INTEGER NOT NULL DEFAULT 0;

CREATE INDEX messages_by_second ON messages(channel_id, sent_at, id);
UPDATE messages SET sent_ms = sent_at * 1000 + MIN(999, (
    SELECT COUNT(*) FROM messages m
    WHERE m.channel_id = messages.channel_id AND m.sent_at = messages.sent_at AND m.id < messages.id
));
DROP INDEX messages_by_second;

CREATE INDEX messages_by_channel_time ON messages(channel_id, sent_ms);

-- How far each identity has read each IRC target (draft/read-marker), shared by all of its IRC
-- connections. `target` is `c:<channel id>` or `u:<uid>`. Only ever moves forward.
CREATE TABLE read_markers (
    uid      TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    target   TEXT NOT NULL,
    read_ms  INTEGER NOT NULL,
    PRIMARY KEY (uid, target)
);
