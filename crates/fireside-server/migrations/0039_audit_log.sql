-- The audit log: who kicked, banned or unbanned whom, and who changed which channels and categories
-- (see fireside_proto::audit). Rows are only ever added, and dropped once they're old.
-- Nothing here refers to other tables: an entry outlives the people, channel and role it names, which
-- are as they were called at the time.
-- AUTOINCREMENT so an id is never used again: ids are what pages go by.
CREATE TABLE audit_log (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    at            INTEGER NOT NULL,
    by_uid        TEXT NOT NULL,
    by_nickname   TEXT NOT NULL,
    -- AuditKind::key.
    kind          TEXT NOT NULL,
    -- A UID, or the id of a channel or category.
    target_id     TEXT NOT NULL,
    target_name   TEXT NOT NULL,
    -- `text` or `voice` if the target is a channel.
    channel_kind  TEXT,
    -- Whose override changed.
    role_id       TEXT,
    role_name     TEXT,
    reason        TEXT NOT NULL,
    -- A JSON list of AuditChange.
    changes       TEXT NOT NULL
);

-- Kicks and bans can be few among many channel changes. Queries have to repeat the condition word for
-- word to use this. The other pages read the newest rows, which are mostly the ones they want.
CREATE INDEX audit_log_members ON audit_log(id) WHERE kind IN ('kick', 'ban', 'unban');
