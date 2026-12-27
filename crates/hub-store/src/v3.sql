BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS activities(
    record_id INTEGER PRIMARY KEY REFERENCES records(id) ON DELETE CASCADE,
    activity_key TEXT NOT NULL UNIQUE, parent_session TEXT,
    turn_id TEXT, state TEXT CHECK(state IN ('incomplete','completed','failed','aborted','unknown'))
);
CREATE INDEX IF NOT EXISTS activity_turn ON activities(turn_id);
CREATE TABLE IF NOT EXISTS log_positions(
    source TEXT PRIMARY KEY, line INTEGER NOT NULL, session TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS corruptions(
    source TEXT NOT NULL, file TEXT NOT NULL, line INTEGER NOT NULL, class TEXT NOT NULL,
    PRIMARY KEY(source,line)
);
CREATE INDEX IF NOT EXISTS corrupt_file ON corruptions(file);
-- A late completion cannot mask an error or affect a different turn.
-- Derive the aggregate from durable events so retention also retires turn data.
CREATE VIEW IF NOT EXISTS turn_states AS
 SELECT session,turn_id,
 CASE WHEN max(state='failed') THEN 'failed'
      WHEN max(state='aborted') THEN 'aborted'
      WHEN max(state='completed') THEN 'completed'
      WHEN max(state='unknown') THEN 'unknown'
      ELSE 'incomplete' END AS state
 FROM records JOIN activities ON records.id=activities.record_id
 WHERE origin='codex' AND turn_id IS NOT NULL AND state IS NOT NULL
 GROUP BY session,turn_id;
PRAGMA user_version=3;
COMMIT;
