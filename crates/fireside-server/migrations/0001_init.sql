-- Identities that have connected at least once, keyed by UID.
CREATE TABLE users (
    uid         TEXT PRIMARY KEY NOT NULL,
    public_key  BLOB NOT NULL,
    nickname    TEXT NOT NULL,
    first_seen  INTEGER NOT NULL,
    last_seen   INTEGER NOT NULL,
    ban_reason  TEXT
);

-- Server groups (e.g. 'admin') granted to an identity.
CREATE TABLE user_groups (
    uid    TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    grp    TEXT NOT NULL,
    PRIMARY KEY (uid, grp)
);

-- One-time privilege keys that grant a group when redeemed, like TeamSpeak tokens.
CREATE TABLE privilege_keys (
    token       TEXT PRIMARY KEY NOT NULL,
    grp         TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    used_by     TEXT REFERENCES users(uid),
    used_at     INTEGER
);

CREATE TABLE channels (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    name      TEXT NOT NULL,
    kind      TEXT NOT NULL CHECK (kind IN ('text', 'voice')),
    position  INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE messages (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id       INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    author_uid       TEXT NOT NULL,
    author_nickname  TEXT NOT NULL,
    body             TEXT NOT NULL,
    sent_at          INTEGER NOT NULL
);

CREATE INDEX messages_by_channel ON messages(channel_id, id);
