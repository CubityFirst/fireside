-- Who's timed out (see fireside_proto::timeouts). The server deletes a row when its time is up.
CREATE TABLE timeouts (
    uid         TEXT PRIMARY KEY REFERENCES users(uid) ON DELETE CASCADE,
    -- Unix seconds.
    until       INTEGER NOT NULL,
    -- How long it was set for.
    secs        INTEGER NOT NULL,
    reason      TEXT NOT NULL,
    -- NULL for the host. The nickname is theirs at the time, and stays if they're pruned.
    by_uid      TEXT,
    by_nickname TEXT
);

-- TIMEOUT_MEMBERS (bit 43) is new. Roles that may ban people (bit 41) may time them out: it does
-- less. Roles that have that through MEMBER_MANAGEMENT or ADMINISTRATOR get this the same way, so
-- nothing is stored on them.
UPDATE roles SET permissions = permissions | 8796093022208 WHERE permissions & 2199023255552 != 0;

-- They're in the audit log with kicks and bans, so the index for those (0039) has them too. Queries
-- have to repeat the condition word for word to use this.
DROP INDEX audit_log_members;
CREATE INDEX audit_log_members ON audit_log(id)
    WHERE kind IN ('kick', 'ban', 'unban', 'timeout', 'timeout_lifted', 'timeout_ended');
