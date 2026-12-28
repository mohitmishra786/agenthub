BEGIN IMMEDIATE;
-- Only hashes, counters and scrubbed session identifiers are stored here.
CREATE TABLE IF NOT EXISTS inventory(origin TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS historical(
    fingerprint TEXT PRIMARY KEY, file TEXT NOT NULL, boundary INTEGER NOT NULL,
    line INTEGER NOT NULL, session TEXT NOT NULL, cutoff INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS historical_path ON historical(file);
CREATE TABLE IF NOT EXISTS opencode_pending(
    source TEXT NOT NULL, off INTEGER NOT NULL, PRIMARY KEY(source,off)
);
CREATE TABLE IF NOT EXISTS opencode_seen(file TEXT PRIMARY KEY, stamp TEXT NOT NULL);
PRAGMA user_version=7;
COMMIT;
