-- Webhooks and apps (see fireside_proto::integration). `owner_uid` is who made one or last gave it
-- a new secret; it works for as long as they could still make it. No foreign key: a pruned owner
-- pauses it rather than deleting it. Ids aren't reused, because messages name their author by id.
CREATE TABLE webhooks (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id   INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    avatar       BLOB,
    -- SHA-256 of the secret in its URL. The secret itself isn't kept.
    secret_hash  BLOB NOT NULL,
    owner_uid    TEXT NOT NULL,
    -- Unix seconds.
    last_used    INTEGER
);
CREATE INDEX webhooks_by_channel ON webhooks(channel_id);

CREATE TABLE apps (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    name       TEXT NOT NULL,
    avatar     BLOB,
    endpoint   TEXT NOT NULL,
    -- Signs requests to the endpoint, so unlike a webhook's it has to be kept as it is.
    secret     TEXT NOT NULL,
    owner_uid  TEXT NOT NULL
);

CREATE TABLE app_channels (
    app_id      INTEGER NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    channel_id  INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    PRIMARY KEY (app_id, channel_id)
);
CREATE INDEX app_channels_by_channel ON app_channels(channel_id);

CREATE TABLE app_commands (
    app_id       INTEGER NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    description  TEXT NOT NULL,
    position     INTEGER NOT NULL,
    PRIMARY KEY (app_id, name)
);

-- When each person last ran a command in a channel, for slow mode: what a command posts is the
-- app's message, not theirs. Kept only for as long as slow mode can last.
CREATE TABLE last_commands (
    channel_id  INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    uid         TEXT NOT NULL,
    -- Unix seconds.
    at          INTEGER NOT NULL,
    PRIMARY KEY (channel_id, uid)
) WITHOUT ROWID;
