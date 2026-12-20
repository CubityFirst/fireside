-- Who a message pings (see fireside_proto::mention): UIDs separated by spaces, checked against
-- the body when it was sent, and @everyone / @here when the author was allowed to.
ALTER TABLE messages ADD COLUMN pings TEXT NOT NULL DEFAULT '';
ALTER TABLE messages ADD COLUMN mass_mention TEXT CHECK (mass_mention IN ('everyone', 'here'));
