-- (users.security_level, the level at the latest connection, comes from 0004_user_profiles.)

-- How each identity first joined (fireside_proto::JoinMethod), written on the first connection
-- only. NULL means it joined before this was recorded (JoinMethod::Unknown); 'key' rows keep the
-- key's first JOIN_KEY_PREFIX characters and the group it named.
ALTER TABLE users ADD COLUMN joined_via TEXT CHECK (joined_via IN ('invite', 'key'));
ALTER TABLE users ADD COLUMN join_key TEXT;
ALTER TABLE users ADD COLUMN join_group TEXT;
