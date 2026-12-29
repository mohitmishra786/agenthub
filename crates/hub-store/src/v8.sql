BEGIN IMMEDIATE;
-- Small blobs share compressed frames. A blob is a range of the unpacked frame.
CREATE TABLE pack_frames(id INTEGER PRIMARY KEY, raw INTEGER NOT NULL, data BLOB NOT NULL);
CREATE TABLE packed(
    hash BLOB PRIMARY KEY, frame INTEGER NOT NULL, start INTEGER NOT NULL, len INTEGER NOT NULL
) WITHOUT ROWID;
-- Every record up to this one is packed or not suitable for it.
CREATE TABLE pack_cursor(id INTEGER PRIMARY KEY CHECK(id=1), record INTEGER NOT NULL);
INSERT INTO pack_cursor VALUES(1,0);
-- Set when the archived text is only an excerpt of the original.
ALTER TABLE records ADD COLUMN truncated INTEGER NOT NULL DEFAULT 0;
-- Usage from telemetry of a harness whose logs already count it.
ALTER TABLE records ADD COLUMN observed_in INTEGER NOT NULL DEFAULT 0;
ALTER TABLE records ADD COLUMN observed_out INTEGER NOT NULL DEFAULT 0;
CREATE TABLE IF NOT EXISTS cards(session TEXT PRIMARY KEY,summary TEXT,updated INTEGER,error TEXT);
ALTER TABLE cards ADD COLUMN project TEXT;
PRAGMA user_version=8;
COMMIT;
