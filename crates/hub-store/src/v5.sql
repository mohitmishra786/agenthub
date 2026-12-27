BEGIN IMMEDIATE;
-- Vendors repeat one response's usage on several rows. Keys are hashes.
CREATE TABLE IF NOT EXISTS usage_seen(key TEXT PRIMARY KEY) WITHOUT ROWID;
PRAGMA user_version=5;
COMMIT;
