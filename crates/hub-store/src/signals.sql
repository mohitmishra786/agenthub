BEGIN IMMEDIATE;
-- What a handoff is made of, taken from the records while they arrive. These tables were
-- added without a new version of the layout, so that 0.4 can still open the store. It
-- ignores them, and what it archives meanwhile is read again later.
CREATE TABLE IF NOT EXISTS signals(
    id INTEGER PRIMARY KEY, key BLOB NOT NULL UNIQUE, session TEXT NOT NULL, ts INTEGER NOT NULL,
    -- 0 prompt, 1 reply, 2 recap, 3 call, 4 limit
    kind INTEGER NOT NULL, tool TEXT, body TEXT, ok INTEGER, code INTEGER, detail TEXT,
    -- The record that shows it, for failures and texts.
    blob BLOB
);
CREATE INDEX IF NOT EXISTS signals_session ON signals(session,kind,ts,id);
CREATE TABLE IF NOT EXISTS signal_sessions(
    session TEXT PRIMARY KEY, origin TEXT NOT NULL, cwd TEXT, started INTEGER NOT NULL,
    updated INTEGER NOT NULL, context REAL, limited INTEGER,
    -- The log that the session is in, and its name in `checkpoints`.
    log TEXT, source TEXT
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS signal_sessions_updated ON signal_sessions(updated);
CREATE TABLE IF NOT EXISTS limits(
    origin TEXT PRIMARY KEY, five REAL, five_reset INTEGER, week REAL, week_reset INTEGER,
    ts INTEGER NOT NULL, limited INTEGER
) WITHOUT ROWID;
-- Sessions with records that no signals were taken from yet.
CREATE TABLE IF NOT EXISTS signal_pending(session TEXT PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS signal_state(id INTEGER PRIMARY KEY CHECK(id=1), covered INTEGER NOT NULL);
INSERT OR IGNORE INTO signal_state VALUES(1,0);
-- Summaries that a model wrote. `upto` is the time of the last signal in it.
CREATE TABLE IF NOT EXISTS summaries(
    id INTEGER PRIMARY KEY, session TEXT NOT NULL, ts INTEGER NOT NULL, upto INTEGER NOT NULL,
    step INTEGER, model TEXT NOT NULL, body TEXT NOT NULL, diff TEXT, tokens INTEGER, ms INTEGER
);
CREATE INDEX IF NOT EXISTS summaries_session ON summaries(session,ts);
COMMIT;
