-- Who a moderator has server muted or deafened (fireside_proto::VoiceState::server_mute and
-- server_deaf), so it outlasts their connections and a restart. One row per identity with either
-- set, deleted when both are lifted. `uid` isn't a foreign key: pruning a member doesn't lift it.
CREATE TABLE server_mutes (
    uid       TEXT PRIMARY KEY NOT NULL,
    muted     INTEGER NOT NULL DEFAULT 0,
    deafened  INTEGER NOT NULL DEFAULT 0
);
