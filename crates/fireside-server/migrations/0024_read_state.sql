-- Read state in the app (see fireside_proto::reads).

-- For keeping new messages after every marker in their channel.
CREATE INDEX read_markers_by_target ON read_markers(target, read_ms);

-- How far each identity has read each channel: the id of a message that is or was in it, or no row
-- for nothing. IRC clients' `c:<channel id>` read markers (migration 0008) are the same position as
-- a time, and both always move together. The id is kept as well because the message may be deleted,
-- and the position mustn't move back when it is.
CREATE TABLE read_positions (
    uid         TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    channel_id  INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    message_id  INTEGER NOT NULL,
    PRIMARY KEY (uid, channel_id)
) WITHOUT ROWID;
CREATE INDEX read_positions_by_channel ON read_positions(channel_id);

-- Where an identity has said over IRC how far it read, that's its position. Elsewhere it has said
-- nothing, and would find years of messages unread, so it starts at the newest message, as
-- newcomers do, on IRC too.
INSERT INTO read_markers (uid, target, read_ms)
    WITH newest AS MATERIALIZED (
        SELECT c.id AS channel, (SELECT MAX(sent_ms) FROM messages WHERE channel_id = c.id) AS ms FROM channels c
    )
    SELECT u.uid, 'c:' || n.channel, n.ms FROM users u CROSS JOIN newest n WHERE n.ms IS NOT NULL
    ON CONFLICT(uid, target) DO NOTHING;
INSERT INTO read_positions (uid, channel_id, message_id)
    SELECT * FROM (
        SELECT r.uid, c.id, (SELECT m.id FROM messages m WHERE m.channel_id = c.id AND m.sent_ms <= r.read_ms
                             ORDER BY m.sent_ms DESC LIMIT 1) AS message
        FROM channels c CROSS JOIN read_markers r ON r.target = 'c:' || c.id
    ) WHERE message IS NOT NULL;

-- Messages that mention anyone, for counting and listing those that mention you. Queries have to
-- repeat the condition word for word to use this.
CREATE INDEX messages_pinging ON messages(channel_id, id)
    WHERE pings <> '' OR role_pings <> '' OR mass_mention IS NOT NULL;

-- Who each `@here` reached: whoever was connected and could see the channel when it was sent.
CREATE TABLE here_pings (
    message_id  INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    uid         TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    PRIMARY KEY (message_id, uid)
) WITHOUT ROWID;
CREATE INDEX here_pings_by_uid ON here_pings(uid);
