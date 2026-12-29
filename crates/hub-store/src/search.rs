//! Keep literal spelling separate from the expanded FTS terms used for recall.
use super::*;
use rusqlite::{Transaction, TransactionBehavior, functions::FunctionFlags};

pub(super) fn initialize(db: &Connection, home: &Path) -> Result<()> {
    db.create_scalar_function(
        "hub_exact",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| Ok(exact(ctx.get_raw(0).as_str()?, ctx.get_raw(1).as_str()?)),
    )?;
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? < 6 {
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
        if tx.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? < 6 {
            if tx.prepare("SELECT 1 FROM search LIMIT 1")?.exists([])? {
                space::check(&space::estimate(&tx, home)?)?;
            }
            tx.execute_batch("CREATE VIRTUAL TABLE search_v6 USING fts5(body,expanded)")?;
            {
                let mut source = tx.prepare("SELECT rowid,body FROM search ORDER BY rowid")?;
                let mut rows = source.query([])?;
                let mut insert =
                    tx.prepare("INSERT INTO search_v6(rowid,body,expanded) VALUES(?,?,?)")?;
                while let Some(row) = rows.next()? {
                    let (body, expanded) = excerpt::project(row.get_ref(1)?.as_str()?);
                    insert.execute(params![row.get::<_, i64>(0)?, body, expanded])?;
                }
            }
            tx.execute_batch(
                "DROP TABLE search; ALTER TABLE search_v6 RENAME TO search; PRAGMA user_version=6;",
            )?;
        }
        tx.commit()?;
    }
    Ok(())
}

fn exact(body: &str, needle: &str) -> bool {
    let path = needle.contains(['/', '\\']);
    let boundary = |c: char| {
        !c.is_alphanumeric() && c != '_' && !(path && matches!(c, '/' | '\\' | '.' | '-'))
    };
    body.match_indices(needle).any(|(start, _)| {
        body[..start].chars().next_back().is_none_or(boundary)
            && body[start + needle.len()..]
                .chars()
                .next()
                .is_none_or(boundary)
    })
}

/// Which records a search returns.
#[derive(Debug, Clone, Default)]
pub struct Scope<'a> {
    /// `claude`, `codex`, `gemini`, `opencode`, `delegate` or `otlp`.
    pub origin: Option<&'a str>,
    /// Identifier of the project that a session started in or changed files of.
    pub project: Option<&'a str>,
    /// Number of results, at most 100.
    pub limit: usize,
}
pub const ORIGINS: [&str; 6] = ["claude", "codex", "gemini", "opencode", "delegate", "otlp"];

impl Store {
    pub fn search(&self, text: &str, limit: usize) -> Result<Vec<Value>> {
        self.search_in(
            text,
            &Scope {
                limit,
                ..Default::default()
            },
        )
    }
    /// The best records, with exact spellings first. Harnesses take turns, so that one
    /// with many sessions does not hide the others, and so do sessions after three
    /// records. Telemetry comes last, because it only repeats what logs say.
    pub fn search_in(&self, text: &str, scope: &Scope) -> Result<Vec<Value>> {
        if let Some(origin) = scope.origin {
            ensure!(
                ORIGINS.contains(&origin),
                "unknown origin, use one of {}",
                ORIGINS.join(", ")
            );
        }
        let clean = scrub(text);
        let needle = clean.as_str().trim();
        let tokens = query(needle);
        if tokens.is_empty() {
            return Ok(vec![]);
        }
        // Also match the unsplit spelling (e.g. an acronym in an older index).
        let q = if needle.len() <= 512 {
            format!("({tokens}) OR \"{}\"", needle.replace('"', "\"\""))
        } else {
            tokens
        };
        let mut stmt = self.db.prepare(
            "WITH hits AS MATERIALIZED (
               SELECT rowid AS id,hub_exact(body,?2) AS exact,bm25(search,4.0,1.0) AS score
               FROM search WHERE search MATCH ?1),
             found AS (
               SELECT hits.*,session,blob,ts,origin,origin LIKE 'otlp/%' AS otlp,
                 row_number() OVER (PARTITION BY exact,session ORDER BY score,hits.id) AS nth
               FROM hits JOIN records USING(id)
               WHERE (?4 IS NULL OR origin=?4 OR (?4='otlp' AND origin LIKE 'otlp/%'))
                 AND (?5 IS NULL OR session IN (
                   SELECT session FROM session_info WHERE project=?5
                   UNION SELECT session FROM cards WHERE project=?5
                   UNION SELECT session FROM edges WHERE repo=?5)))
             SELECT session,origin,blob,ts FROM found
             ORDER BY exact DESC,otlp,
               row_number() OVER (PARTITION BY exact,origin ORDER BY (nth-1)/3,score,id),score,id
             LIMIT ?3",
        )?;
        let limit = scope.limit.clamp(1, 100) as i64;
        let results = stmt.query_map(
            params![q, needle, limit, scope.origin, scope.project],
            |r| {
                Ok(json!({
                    "session":r.get::<_,String>(0)?,"origin":r.get::<_,String>(1)?,
                    "blob":r.get::<_,String>(2)?,"timestamp":r.get::<_,Option<i64>>(3)?
                }))
            },
        )?;
        Ok(results.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rank(needle: &str, near: &str) -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        // BM25 alone favors the shorter document with repeated constituent words.
        let noisy = format!("{} {needle}", "background words ".repeat(100));
        for (i, (session, body)) in [("near", near.repeat(10)), ("exact", noisy)]
            .into_iter()
            .enumerate()
        {
            db.append(Record {
                source: "rank",
                offset: i as i64,
                origin: "test",
                session,
                tokens_in: 0,
                tokens_out: 0,
                observed: (0, 0),
                truncated: false,
                payload: &scrub(&body),
            })?;
        }
        let hits = db.search(needle, 10)?;
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["session"], "exact");
        assert_eq!(db.search(needle, 1)?[0], hits[0]);
        Ok(())
    }
    #[test]
    fn snake_case() -> Result<()> {
        rank("parse_config", "parse config parse_config_extra ")
    }
    #[test]
    fn camel_case() -> Result<()> {
        rank("parseConfig", "parse config ParseConfig ")
    }
    #[test]
    fn exact_path() -> Result<()> {
        rank("src/foo/bar.rs", "test/src/foo/bar.rs src foo bar rs ")
    }
    #[test]
    fn network_error() -> Result<()> {
        rank("ERR_CONNECTION_REFUSED", "ERR CONNECTION REFUSED ")
    }
    #[test]
    fn compiler_code() -> Result<()> {
        rank("E0425", "e0425 E0425_more ")
    }
    #[test]
    fn harnesses_and_sessions_take_turns() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let mut offset = 0;
        let mut add = |origin: &str, session: &str, count: usize| -> Result<()> {
            for _ in 0..count {
                offset += 1;
                // Longer texts rank lower.
                let text = format!("needle {} {offset}", "filler ".repeat(offset as usize));
                db.append(Record {
                    source: "log",
                    offset,
                    origin,
                    session,
                    tokens_in: 0,
                    tokens_out: 0,
                    observed: (0, 0),
                    truncated: false,
                    payload: &scrub(&text),
                })?;
            }
            Ok(())
        };
        add("otlp/logs", "otlp", 3)?;
        add("claude", "busy", 60)?;
        add("claude", "other", 1)?;
        add("codex", "c", 2)?;
        add("opencode", "o", 1)?;
        db.session_project("c", "codex", "p")?;
        db.session_project("o", "opencode", "p")?;
        let find = |scope: Scope| -> Result<Vec<String>> {
            let found = db.search_in("needle", &scope)?;
            Ok(found
                .iter()
                .map(|v| v["session"].as_str().unwrap().to_owned())
                .collect())
        };
        let all = |limit| Scope {
            limit,
            ..Default::default()
        };
        assert_eq!(
            find(all(7))?,
            ["busy", "c", "o", "busy", "c", "busy", "other"]
        );
        assert_eq!(find(all(1000))?.len(), 67);
        assert_eq!(find(all(1000))?[64..], ["otlp", "otlp", "otlp"]);
        let only = |origin| Scope {
            origin: Some(origin),
            ..all(20)
        };
        assert_eq!(find(only("codex"))?, ["c", "c"]);
        assert_eq!(find(only("otlp"))?.len(), 3);
        assert_eq!(find(only("gemini"))?.len(), 0);
        assert!(find(only("cursor")).is_err());
        let project = |project| Scope {
            project: Some(project),
            ..all(20)
        };
        assert_eq!(find(project("p"))?, ["c", "o", "c"]);
        assert!(find(project("q"))?.is_empty());
        // A session that started elsewhere and changed a file there.
        db.db.execute(
            "INSERT INTO edges VALUES('q','a.rs',1,2,'','other','claude',1)",
            [],
        )?;
        assert_eq!(find(project("q"))?, ["other"]);
        Ok(())
    }
    #[test]
    fn existing_fts_rows_survive_upgrade() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open(tmp.path().join("state.db"))?;
        db.execute_batch(include_str!("schema.sql"))?;
        db.execute_batch("INSERT INTO records(source,off,origin,session,blob) VALUES('log',1,'codex','legacy','blob');
            INSERT INTO search(rowid,body) VALUES (1,'parseConfig parse Config');")?;
        drop(db);
        let store = Store::open(tmp.path())?;
        for q in ["parseConfig", "parse config"] {
            assert_eq!(store.search(q, 1)?[0]["session"], "legacy");
        }
        assert!(store.search("!?", 1)?.is_empty());
        assert!(store.search("parse\" OR *", 1)?.is_empty());
        Ok(())
    }
}

#[test]
fn compact_upgrade_preserves_archive_and_cursor() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = Store::open(tmp.path())?;
    let text = format!(
        "{} {} src/test/path.rs ERR_CONNECTION_REFUSED",
        "abcd".repeat(60000),
        "parseConfig ".repeat(300)
    );
    let full = scrub(&text);
    let id = db.append(Record {
        source: "input",
        offset: 17,
        session: "work",
        origin: "test",
        payload: &full,
        tokens_in: 1,
        tokens_out: 2,
        observed: (0, 0),
        truncated: false,
    })?;
    db.db.execute(
        "UPDATE search SET body=?,expanded=? WHERE rowid=1",
        params![text, text],
    )?;
    db.db.execute_batch(UNDO_V8)?;
    db.db.execute_batch("PRAGMA user_version=5")?;
    drop(db);
    let mut db = Store::open(tmp.path())?;
    let (a, b): (i64, i64) = db.db.query_row(
        "SELECT length(CAST(body AS BLOB)),length(CAST(expanded AS BLOB)) FROM search",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert!(a <= 1536 && b <= 512);
    assert_eq!(db.checkpoint("input")?, 17);
    assert_eq!(db.get(&id)?, full.as_bytes());
    assert_eq!(db.search("ERR_CONNECTION_REFUSED", 1)?[0]["blob"], id);
    db.maintain(Upkeep {
        vacuum: true,
        ..Default::default()
    })?;
    assert!(tmp.path().join("state.db").metadata()?.len() < 300_000);
    Ok(())
}
