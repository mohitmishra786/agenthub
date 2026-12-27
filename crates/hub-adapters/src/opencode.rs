use anyhow::Result;
use hub_schema::now;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::path::Path;
pub fn extract(v: &Value) -> (String, &Value) {
    (
        super::session(&v["info"]),
        v.pointer("/info/tokens").unwrap_or(&v["tokens"]),
    )
}
/// Rows visited by one call, which bounds the transaction of the caller.
const PAGE: i64 = 200;
/// An unfinished response blocks later rows for at most this long.
const STALLED_MS: i64 = 3_600_000;
const MAX_ROW: usize = 4 * 1024 * 1024;

/// One immutable view of a database in either known layout.
pub struct Snapshot {
    db: Connection,
    sql: String,
    /// Row IDs of the two layouts are unrelated, so their cursors must differ.
    pub layout: &'static str,
}
impl Snapshot {
    /// SQLite immutable snapshots avoid acquiring vendor locks or creating sidecars.
    /// Newly committed WAL rows become visible after the vendor checkpoints them.
    pub fn open(path: &Path) -> Result<Option<Self>> {
        let path = path.canonicalize()?;
        let uri = path
            .to_string_lossy()
            .replace('%', "%25")
            .replace('?', "%3F")
            .replace('#', "%23");
        let db = Connection::open_with_flags(
            format!("file:{uri}?immutable=1&mode=ro"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?;
        db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
        let has = |table: &str, columns: &[&str]| -> Result<bool> {
            let plain: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_list WHERE name=? AND type='table' AND wr=0)",
                [table],
                |r| r.get(0),
            )?;
            let mut stmt = db.prepare("SELECT 1 FROM pragma_table_info(?) WHERE name=?")?;
            for column in columns {
                if !stmt.exists([table, column])? {
                    return Ok(false);
                }
            }
            Ok(plain)
        };
        let text = "typeof(session_id)='text' AND typeof(data)='text' ORDER BY rowid LIMIT ?";
        let (layout, sql) = if has(
            "session_message",
            &["id", "session_id", "type", "data", "time_updated"],
        )? {
            let parts = if has("session_part", &["message_id", "ordinal", "data"])? {
                "(SELECT json_group_array(json(data)) FROM (SELECT data FROM session_part
                    WHERE message_id=m.id AND json_valid(data) ORDER BY ordinal))"
            } else {
                "NULL"
            };
            (
                "session_message",
                format!(
                    "SELECT rowid,session_id,data,type,time_updated,{parts}
                     FROM session_message m WHERE rowid>? AND {text}"
                ),
            )
        } else if has("message", &["session_id", "data"])? {
            (
                "message",
                format!(
                    "SELECT rowid,session_id,data,NULL,NULL,NULL FROM message WHERE rowid>? AND {text}"
                ),
            )
        } else {
            return Ok(None);
        };
        Ok(Some(Self { db, sql, layout }))
    }
    /// Visit one page after a row. Return the last row seen, if any.
    pub fn read(
        &self,
        after: i64,
        mut visit: impl FnMut(i64, String) -> Result<()>,
    ) -> Result<Option<i64>> {
        let mut stmt = self.db.prepare_cached(&self.sql)?;
        let mut rows = stmt.query([after, PAGE])?;
        let mut last = None;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let (Ok(session), Ok(text)) = (row.get::<_, String>(1), row.get::<_, String>(2)) else {
                last = Some(id);
                continue;
            };
            let Ok(Value::Object(mut data)) = serde_json::from_str(&text) else {
                last = Some(id);
                continue;
            };
            let kind: Option<String> = row.get(3).unwrap_or_default();
            // The row is updated in place until the response completes.
            if kind.as_deref() == Some("assistant")
                && data.get("time").is_none_or(|t| t["completed"].is_null())
                && row.get::<_, i64>(4).unwrap_or_default()
                    > now().saturating_mul(1000) - STALLED_MS
            {
                break;
            }
            if let Some(kind) = kind {
                data.insert("type".into(), kind.into());
            }
            if let Ok(Some(parts)) = row.get::<_, Option<String>>(5)
                && parts.len() + text.len() < MAX_ROW
                && let Ok(Value::Array(parts)) = serde_json::from_str(&parts)
                && !parts.is_empty()
            {
                data.insert("content".into(), parts.into());
            }
            data.insert("session_id".into(), session.into());
            visit(id, Value::Object(data).to_string())?;
            last = Some(id);
        }
        Ok(last)
    }
}
