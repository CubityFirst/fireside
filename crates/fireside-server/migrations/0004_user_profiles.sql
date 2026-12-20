-- Profile card details each identity last used: bio, banner colour and links.
ALTER TABLE users ADD COLUMN bio TEXT NOT NULL DEFAULT '';
-- Banner colour as 0xRRGGBB, or NULL for none.
ALTER TABLE users ADD COLUMN banner INTEGER;
-- Security level at the last connection, for looking up people who are offline.
ALTER TABLE users ADD COLUMN security_level INTEGER NOT NULL DEFAULT 0;

CREATE TABLE user_links (
    uid       TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    position  INTEGER NOT NULL,
    label     TEXT NOT NULL,
    url       TEXT NOT NULL,
    PRIMARY KEY (uid, position)
);
