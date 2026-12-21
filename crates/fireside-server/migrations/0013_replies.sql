-- The message a message answers (see fireside_proto::reply), in the same channel. No foreign
-- key: when the original is deleted the reply keeps pointing at it and shows it as deleted.
ALTER TABLE messages ADD COLUMN reply_to INTEGER;
