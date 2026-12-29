//! Advance the byte cursor and logical position in the same transaction as each event.
use super::*;

pub struct Activity<'a> {
    pub key: &'a str,
    pub line: i64,
    pub parent_session: Option<&'a str>,
    pub turn_id: Option<&'a str>,
    pub state: Option<&'a str>,
    /// Rows sharing this key describe one response. Count its tokens once.
    pub usage_key: Option<&'a str>,
}

impl Store {
    pub fn flag_corrupt(
        &self,
        source: &str,
        offset: i64,
        line: i64,
        session: &str,
        file: &str,
        class: &str,
    ) -> Result<()> {
        self.atomically(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO corruptions(source,file,line,class) VALUES(?,?,?,?)",
                params![source, file, line, class],
            )?;
            advance(tx, source, offset, Some((line, session)))
        })
    }
    /// Whether usage with this key was not counted before.
    pub fn count_once(&self, key: &str) -> Result<bool> {
        Ok(self
            .db
            .execute("INSERT OR IGNORE INTO usage_seen VALUES(?)", [key])?
            > 0)
    }
    pub fn append_activity(&self, rec: Record<'_>, activity: Activity<'_>) -> Result<()> {
        // Copied transcripts can have different envelopes for the same message.
        // Skip the extra CAS write but still advance this copy's cursor.
        if self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM activities WHERE activity_key=?)",
            [activity.key],
            |r| r.get::<_, bool>(0),
        )? {
            return self.atomically(|tx| {
                advance(
                    tx,
                    rec.source,
                    rec.offset,
                    Some((activity.line, rec.session)),
                )
            });
        }
        self.append_inner(rec, Some(activity))?;
        Ok(())
    }
}

pub(super) fn advance(
    tx: &Connection,
    source: &str,
    off: i64,
    position: Option<(i64, &str)>,
) -> Result<()> {
    let updated=tx.execute("INSERT INTO checkpoints(source,off) VALUES(?,?) ON CONFLICT(source) DO UPDATE SET off=excluded.off WHERE excluded.off>=off",params![source,off])?;
    if updated > 0
        && let Some((line, session)) = position
    {
        tx.execute(
            "INSERT INTO log_positions(source,line,session) VALUES(?,?,?)
             ON CONFLICT(source) DO UPDATE SET line=excluded.line, session=excluded.session",
            params![source, line, session],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn upgrade(version: i64) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open(tmp.path().join("state.db"))?;
        db.execute_batch(include_str!("schema.sql"))?;
        if version == 2 {
            db.execute_batch(include_str!("v2.sql"))?;
        }
        db.execute_batch("INSERT INTO checkpoints VALUES('existing',42);
            INSERT INTO records(source,off,origin,session,blob) VALUES('existing',42,'codex','original','abc');")?;
        drop(db);
        let store = Store::open(tmp.path())?;
        assert_eq!(store.checkpoint("existing")?, 42);
        assert_eq!(
            store
                .db
                .query_row("SELECT session FROM records", [], |r| r.get::<_, String>(0))?,
            "original"
        );
        assert_eq!(
            store
                .db
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            VERSION
        );
        Ok(())
    }
    #[test]
    fn preserves_v1() -> Result<()> {
        upgrade(1)
    }
    #[test]
    fn preserves_v2() -> Result<()> {
        upgrade(2)
    }
    #[test]
    fn invalid_activity_rolls_back_index_and_cursor() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Store::open(tmp.path())?;
        let rec = Record {
            source: "source",
            offset: 8,
            origin: "codex",
            session: "a",
            tokens_in: 0,
            tokens_out: 0,
            observed: (0, 0),
            truncated: false,
            payload: &scrub("test"),
        };
        assert!(
            db.append_activity(
                rec,
                Activity {
                    key: "bad",
                    line: 1,
                    parent_session: None,
                    turn_id: Some("A"),
                    state: Some("invalid"),
                    usage_key: None,
                }
            )
            .is_err()
        );
        assert_eq!(db.checkpoint("source")?, 0);
        assert!(db.search("test", 1)?.is_empty());
        assert_eq!(db.stats()?["by_source"], json!([]));
        Ok(())
    }
}
