-- A role's icon (see fireside_proto::role_icon): one of the server's emoji by its id in
-- config.toml, or the hash of a picture in `images`. At most one is set; with neither it has none.
ALTER TABLE roles ADD COLUMN icon_emoji INTEGER;
ALTER TABLE roles ADD COLUMN icon_image BLOB;
