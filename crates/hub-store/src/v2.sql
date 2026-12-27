BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS spans(
    record_id INTEGER NOT NULL REFERENCES records(id) ON DELETE CASCADE,
    trace_id TEXT NOT NULL, span_id TEXT, parent_span_id TEXT,
    harness TEXT, model TEXT, tokens_in INTEGER, tokens_out INTEGER, latency_ms INTEGER
);
CREATE INDEX IF NOT EXISTS span_parent ON spans(trace_id, parent_span_id);
PRAGMA user_version=2;
COMMIT;
