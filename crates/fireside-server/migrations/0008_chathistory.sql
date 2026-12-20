-- Send times in milliseconds, unique and increasing within each channel, so IRC clients can page
-- through history by timestamp (draft/chathistory) without losing messages sent in the same
-- second. New messages get one a millisecond after the channel's latest if the clock says
-- otherwise. Older messages get the same rule in id order: their second, or a millisecond after
-- the message before, whichever is later (so a busy second runs into the next one, never repeats).
-- That's `max(sent_at*1000, previous+1)` unrolled: n + the largest `sent_at*1000 - n` so far.
ALTER TABLE messages ADD COLUMN sent_ms INTEGER NOT NULL DEFAULT 0;

UPDATE messages SET sent_ms = backfill.ms
FROM (
    SELECT id, n + MAX(sent_at * 1000 - n) OVER (PARTITION BY channel_id ORDER BY id) AS ms
    FROM (SELECT id, channel_id, sent_at, ROW_NUMBER() OVER (PARTITION BY channel_id ORDER BY id) AS n FROM messages)
) AS backfill
WHERE messages.id = backfill.id;

CREATE INDEX messages_by_channel_time ON messages(channel_id, sent_ms);

-- How far each identity has read each IRC target (draft/read-marker), shared by all of its IRC
-- connections. `target` is `c:<channel id>` or `u:<uid>`. Only ever moves forward.
CREATE TABLE read_markers (
    uid      TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    target   TEXT NOT NULL,
    read_ms  INTEGER NOT NULL,
    PRIMARY KEY (uid, target)
);
