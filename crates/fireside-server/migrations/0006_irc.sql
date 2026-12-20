-- Passwords for signing in to the IRC gateway as an identity. Only a SHA-256 of each is kept.
CREATE TABLE irc_passwords (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    uid         TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    label       TEXT NOT NULL,
    hash        BLOB NOT NULL UNIQUE,
    created_at  INTEGER NOT NULL,
    last_used   INTEGER
);

CREATE INDEX irc_passwords_by_uid ON irc_passwords(uid);
