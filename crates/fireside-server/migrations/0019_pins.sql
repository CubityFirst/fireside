-- Pinned messages (see fireside_proto::pins): when a message was pinned, and by whom (their UID
-- and their nickname then). All NULL while it isn't pinned.
ALTER TABLE messages ADD COLUMN pinned_at INTEGER;
ALTER TABLE messages ADD COLUMN pinned_by_uid TEXT;
ALTER TABLE messages ADD COLUMN pinned_by_nickname TEXT;
CREATE INDEX messages_pinned ON messages(channel_id, pinned_at) WHERE pinned_at IS NOT NULL;

-- PIN_MESSAGES (bit 28) is new. Roles that could delete others' messages (bit 24) moderate text,
-- so they get it too.
UPDATE roles SET permissions = permissions | 268435456 WHERE permissions & 16777216 != 0;
