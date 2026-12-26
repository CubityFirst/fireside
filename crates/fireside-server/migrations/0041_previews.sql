-- Previews of pictures on channel messages: small copies their senders made (see
-- fireside_proto::attachment). Each belongs to its file and has nothing of its own to say who may see
-- it or how long it stays, so it can't differ from its file in that. A direct message's is a file like
-- any other here, as the server isn't to know.
CREATE TABLE attachment_previews (
    id             BLOB PRIMARY KEY NOT NULL,
    attachment_id  BLOB NOT NULL UNIQUE REFERENCES attachments(id) ON DELETE CASCADE,
    -- Its name in the attachments folder.
    file           TEXT NOT NULL UNIQUE,
    size           INTEGER NOT NULL
);

CREATE TRIGGER attachment_previews_deleted AFTER DELETE ON attachment_previews BEGIN
    INSERT OR IGNORE INTO attachment_trash (file) VALUES (OLD.file);
END;
