-- The status each identity picked (fireside_proto::Presence::key): online, away, dnd or
-- invisible. Kept between connections and shared by the identity's devices.
ALTER TABLE users ADD COLUMN presence TEXT NOT NULL DEFAULT 'online';
