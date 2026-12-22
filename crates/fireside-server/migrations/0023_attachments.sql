-- Files attached to messages (see fireside_proto::attachment). The bytes are in the attachments
-- folder under `file`, a name the server makes up. A file is for a channel or for a direct
-- message to `dm_to` (then it's encrypted, and `name` and `media_type` are empty), and is
-- `claimed` once a message names it. Direct messages are gone from here once delivered, so their
-- files have no message to point at.
CREATE TABLE attachments (
    id          BLOB PRIMARY KEY NOT NULL,
    file        TEXT NOT NULL UNIQUE,
    uploader    TEXT NOT NULL,
    channel_id  INTEGER REFERENCES channels(id) ON DELETE CASCADE,
    message_id  INTEGER REFERENCES messages(id) ON DELETE CASCADE,
    dm_to       TEXT REFERENCES users(uid) ON DELETE CASCADE,
    claimed     INTEGER NOT NULL DEFAULT 0,
    position    INTEGER NOT NULL DEFAULT 0,
    name        TEXT NOT NULL,
    media_type  TEXT NOT NULL,
    size        INTEGER NOT NULL,
    -- When it was uploaded, then when a message claimed it. Unix seconds.
    created_at  INTEGER NOT NULL,
    CHECK ((channel_id IS NULL) <> (dm_to IS NULL))
);

CREATE INDEX attachments_by_message ON attachments(message_id, position);
CREATE INDEX attachments_by_channel ON attachments(channel_id);
CREATE INDEX attachments_by_recipient ON attachments(dm_to);
CREATE INDEX attachments_by_uploader ON attachments(uploader);

-- Files whose row is gone, however it went (its message, channel or recipient deleted, expired),
-- waiting to be deleted from the folder.
CREATE TABLE attachment_trash (
    file  TEXT PRIMARY KEY NOT NULL
);
CREATE TRIGGER attachments_deleted AFTER DELETE ON attachments BEGIN
    INSERT OR IGNORE INTO attachment_trash (file) VALUES (OLD.file);
END;

-- ATTACH_FILES (bit 53) is new. Whoever could post can attach: @everyone, and any role that
-- grants SEND_MESSAGES (bit 48).
UPDATE roles SET permissions = permissions | 9007199254740992
    WHERE id = 0 OR permissions & 281474976710656 != 0;
