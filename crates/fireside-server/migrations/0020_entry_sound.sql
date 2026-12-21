-- The soundboard sound (fireside_proto::SoundId) each identity picked to play instead of the
-- join chime, if any. Kept between connections and shared by the identity's devices.
ALTER TABLE users ADD COLUMN entry_sound INTEGER;
