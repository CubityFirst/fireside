-- End-to-end encrypted direct messages waiting for their recipient. The server can't read
-- `sealed`; it only knows who sent it, to whom, when, and its size. Rows are deleted once the
-- recipient acknowledges them, or after the retention period.
CREATE TABLE direct_messages (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    recipient_uid  TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    sender_uid     TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    format         INTEGER NOT NULL,
    nonce          BLOB NOT NULL,
    ciphertext     BLOB NOT NULL,
    stored_at      INTEGER NOT NULL
);

CREATE INDEX direct_messages_by_recipient ON direct_messages(recipient_uid, id);
CREATE INDEX direct_messages_by_pair ON direct_messages(recipient_uid, sender_uid);
CREATE INDEX direct_messages_by_age ON direct_messages(stored_at);
