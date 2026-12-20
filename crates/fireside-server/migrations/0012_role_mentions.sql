-- @Role mentions (see fireside_proto::mention). `mentionable` lets anyone ping a role; with
-- MENTION_EVERYONE any role can be pinged. `role_pings` holds the role ids a message pinged,
-- separated by spaces, checked against the body when it was sent.
ALTER TABLE roles ADD COLUMN mentionable INTEGER NOT NULL DEFAULT 0;
ALTER TABLE messages ADD COLUMN role_pings TEXT NOT NULL DEFAULT '';
