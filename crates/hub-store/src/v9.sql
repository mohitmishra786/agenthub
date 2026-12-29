BEGIN IMMEDIATE;
-- What agents did, as names, counters and times. No text of a prompt, a command or a
-- file. Times are milliseconds since 1970.
CREATE TABLE tool_calls(
    key TEXT PRIMARY KEY, session TEXT NOT NULL, origin TEXT NOT NULL, tool TEXT,
    -- 0 is an ordinary call, 1 only carries others, 2 was carried by one.
    role INTEGER NOT NULL DEFAULT 0,
    started INTEGER, ended INTEGER, ms INTEGER, ok INTEGER,
    -- The harness measured the time itself, without the wait for a permission.
    exact INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE INDEX tool_calls_session ON tool_calls(session,role);
CREATE TABLE model_usage(
    key TEXT PRIMARY KEY, session TEXT NOT NULL, origin TEXT NOT NULL, model TEXT NOT NULL,
    ts INTEGER, fresh INTEGER NOT NULL, cache_read INTEGER NOT NULL,
    cache_write INTEGER NOT NULL, output INTEGER NOT NULL
) WITHOUT ROWID;
-- `source` is 1 for an account seen in a log and 2 for one that ah selected.
CREATE TABLE session_info(
    session TEXT PRIMARY KEY, origin TEXT NOT NULL, project TEXT,
    auth_mode TEXT, profile TEXT, source INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
-- Programs that ran under memcage.
CREATE TABLE runs(
    id TEXT PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL, project TEXT,
    auth_mode TEXT, profile TEXT, depth INTEGER NOT NULL, started INTEGER NOT NULL,
    ended INTEGER, soft_mb INTEGER NOT NULL, hard_mb INTEGER NOT NULL, peak_mb INTEGER,
    soft_limits INTEGER, pressure_warnings INTEGER, end TEXT, code INTEGER
) WITHOUT ROWID;
CREATE TABLE timings(
    ts INTEGER NOT NULL, kind TEXT NOT NULL, name TEXT NOT NULL, detail TEXT,
    ms REAL NOT NULL, ok INTEGER NOT NULL
);
CREATE INDEX timings_ts ON timings(ts);
-- The folder and model that later rows of a log refer to.
ALTER TABLE log_positions ADD COLUMN cwd TEXT;
ALTER TABLE log_positions ADD COLUMN model TEXT;
CREATE TABLE IF NOT EXISTS edges(
    repo TEXT,path TEXT,lo INTEGER,hi INTEGER,rev TEXT,session TEXT,
    PRIMARY KEY(repo,path,rev,lo,hi,session)
);
ALTER TABLE edges ADD COLUMN origin TEXT;
ALTER TABLE edges ADD COLUMN ts INTEGER;
-- Older hooks wrote the first line when they did not know the lines.
UPDATE OR REPLACE edges SET hi=4294967295 WHERE lo=1 AND hi=1;
UPDATE edges SET ts=(SELECT updated*1000 FROM cards WHERE cards.session=edges.session),
    origin=(SELECT origin FROM records WHERE records.session=edges.session LIMIT 1);
CREATE INDEX edges_session ON edges(session);
PRAGMA user_version=9;
COMMIT;
