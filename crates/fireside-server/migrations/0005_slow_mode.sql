-- Seconds each identity must wait between messages in a text channel. 0 is off.
ALTER TABLE channels ADD COLUMN slow_mode_secs INTEGER NOT NULL DEFAULT 0;

-- Finds someone's last message in a channel, so a restart doesn't reset their slow mode wait.
CREATE INDEX messages_by_author ON messages(channel_id, author_uid, id);
