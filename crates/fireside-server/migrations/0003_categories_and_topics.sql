-- Sidebar categories. Channels can sit in one, or above all of them (category_id NULL).
CREATE TABLE categories (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    name      TEXT NOT NULL,
    position  INTEGER NOT NULL DEFAULT 0
);

ALTER TABLE channels ADD COLUMN topic TEXT NOT NULL DEFAULT '';
ALTER TABLE channels ADD COLUMN category_id INTEGER REFERENCES categories(id) ON DELETE SET NULL;

-- Existing servers keep the layout they had: a text category, then a voice category.
INSERT INTO categories (name, position)
    SELECT 'Text channels', 0 WHERE EXISTS (SELECT 1 FROM channels WHERE kind = 'text');
UPDATE channels SET category_id = (SELECT id FROM categories WHERE name = 'Text channels') WHERE kind = 'text';
INSERT INTO categories (name, position)
    SELECT 'Voice channels', 1 WHERE EXISTS (SELECT 1 FROM channels WHERE kind = 'voice');
UPDATE channels SET category_id = (SELECT id FROM categories WHERE name = 'Voice channels') WHERE kind = 'voice';
