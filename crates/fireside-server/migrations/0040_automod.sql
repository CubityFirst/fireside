-- AutoMod (see fireside_proto::automod). The words and phrases that hold a message back.
CREATE TABLE automod_words (
    word  TEXT PRIMARY KEY NOT NULL
) WITHOUT ROWID;

-- Messages waiting for a moderator. They're kept apart from `messages`, so nothing that reads a
-- channel can show one. `id` and `sent_ms` were taken from there when it was sent, and are what it
-- goes back in with if it's approved. Pruning a member or deleting a channel deletes theirs.
CREATE TABLE held_messages (
    id               INTEGER PRIMARY KEY NOT NULL,
    channel_id       INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    author_uid       TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    author_nickname  TEXT NOT NULL,
    body             TEXT NOT NULL,
    sent_at          INTEGER NOT NULL,
    sent_ms          INTEGER NOT NULL,
    -- As in `messages`.
    pings            TEXT NOT NULL,
    mass_mention     TEXT,
    role_pings       TEXT NOT NULL,
    reply_to         INTEGER,
    -- The listed words it has, as a JSON array.
    words            TEXT NOT NULL
);
CREATE INDEX held_messages_by_channel ON held_messages(channel_id, sent_ms);
CREATE INDEX held_messages_by_author ON held_messages(author_uid);

-- A held message's files: `claimed`, with no `message_id` until it's approved.
ALTER TABLE attachments ADD COLUMN held_id INTEGER REFERENCES held_messages(id) ON DELETE CASCADE;
CREATE INDEX attachments_by_held ON attachments(held_id) WHERE held_id IS NOT NULL;

-- What was decided goes in the audit log, with the channel the message was in.
ALTER TABLE audit_log ADD COLUMN place_id TEXT;
ALTER TABLE audit_log ADD COLUMN place_name TEXT;
-- As audit_log_members.
CREATE INDEX audit_log_automod ON audit_log(id)
    WHERE kind IN ('held_approved', 'held_declined', 'held_withdrawn', 'automod_words');
