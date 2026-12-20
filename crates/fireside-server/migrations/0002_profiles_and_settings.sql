-- Avatars and server icons, keyed by SHA-256 of the bytes.
CREATE TABLE images (
    hash        BLOB PRIMARY KEY NOT NULL,
    bytes       BLOB NOT NULL,
    created_at  INTEGER NOT NULL
);

-- Last profile picture each identity used.
ALTER TABLE users ADD COLUMN avatar BLOB;

-- Per-channel Opus settings (only used by voice channels).
ALTER TABLE channels ADD COLUMN codec TEXT NOT NULL DEFAULT 'opus_voice'
    CHECK (codec IN ('opus_voice', 'opus_music'));
ALTER TABLE channels ADD COLUMN bitrate INTEGER NOT NULL DEFAULT 64000;
