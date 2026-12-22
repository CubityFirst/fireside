-- The server's owner (see fireside_proto::perms): at most one row, set on the host with
-- `fireside-server owner set <UID>` or by the owner handing it on. No row means no owner, which is
-- how every existing server starts: nobody is promoted.
-- No foreign key on purpose: ownership is the identity's, so it outlasts their member row (which
-- pruning deletes) and can be set before they first connect.
CREATE TABLE server_owner (
    id   INTEGER PRIMARY KEY CHECK (id = 1),
    uid  TEXT NOT NULL
);
