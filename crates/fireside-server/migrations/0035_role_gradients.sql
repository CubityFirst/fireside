-- The second colour of a role's gradient (see fireside_proto::role_color), which starts with
-- `color`. NULL for a solid colour, and always with no `color`.
ALTER TABLE roles ADD COLUMN color_end INTEGER;
