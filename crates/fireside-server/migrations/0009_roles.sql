-- Discord-style roles (see fireside_proto::perms). `permissions` holds the u64 bits as an i64.
-- `position` ranks roles: @everyone is 0, the rest are 1..n, unique and contiguous.
-- AUTOINCREMENT so a deleted role's id is never handed to a new one.
CREATE TABLE roles (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    name         TEXT NOT NULL,
    color        INTEGER,
    permissions  INTEGER NOT NULL DEFAULT 0,
    position     INTEGER NOT NULL,
    hoist        INTEGER NOT NULL DEFAULT 0
);

-- @everyone (id 0) gets SEND_MESSAGES | CONNECT_VOICE | SPEAK (bits 48, 49, 50).
INSERT INTO roles (id, name, color, permissions, position, hoist)
    VALUES (0, '@everyone', NULL, 1970324836974592, 0, 0);
-- The built-in Admin role (id 1): ADMINISTRATOR (bit 0), ember orange, listed separately.
INSERT INTO roles (id, name, color, permissions, position, hoist)
    VALUES (1, 'Admin', 15050315, 1, 1, 1);

-- Roles held by each identity. @everyone is implicit and never stored here.
CREATE TABLE member_roles (
    uid      TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    role_id  INTEGER NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
    PRIMARY KEY (uid, role_id)
);

CREATE INDEX member_roles_by_role ON member_roles(role_id);

-- Old 'admin' group members get the Admin role. No other group ever meant anything.
INSERT INTO member_roles (uid, role_id) SELECT uid, 1 FROM user_groups WHERE grp = 'admin';
DROP TABLE user_groups;
