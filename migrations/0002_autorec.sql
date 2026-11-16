CREATE TABLE IF NOT EXISTS autorec (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL,
    pattern     TEXT NOT NULL,
    channel_id  INTEGER REFERENCES channels(id) ON DELETE CASCADE,
    enabled     INTEGER NOT NULL DEFAULT 1,
    created_at  INTEGER NOT NULL
);

ALTER TABLE recordings ADD COLUMN autorec_id INTEGER;
