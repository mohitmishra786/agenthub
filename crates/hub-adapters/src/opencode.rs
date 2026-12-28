use anyhow::Result;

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

const MAX_ROW: usize = 4 * 1024 * 1024;

/// Do not publish usage before an assistant response completes.
pub enum Event {
    Complete(String),
    Pending,
    Skip,
}

pub struct Snapshot {
    db: Connection,
    _scratch: tempfile::TempDir,
    sql: String,
    /// Row IDs of the two layouts are unrelated, so their cursors must differ.
    pub layout: &'static str,
}
impl Snapshot {
    pub fn open(path: &Path) -> Result<Option<Self>> {
        let scratch = super::opencode_copy::capture(path)?;
        let db = Connection::open_with_flags(
            scratch.path().join("snapshot.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        db.execute_batch(
            "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA cache_size=-1024;",
        )?;
        let check: String = db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        anyhow::ensure!(check == "ok", "invalid OpenCode snapshot");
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
                     FROM session_message m WHERE rowid>? AND rowid<=? AND {text}"
                ),
            )
        } else if has("message", &["session_id", "data"])? {
            let timestamp = if has("message", &["time_updated"])? {
                "time_updated"
            } else if has("message", &["updated_at"])? {
                "updated_at"
            } else {
                "NULL"
            };
            (
                "message",
                format!(
                    "SELECT rowid,session_id,data,NULL,{timestamp},NULL FROM message WHERE rowid>? AND rowid<=? AND {text}"
                ),
            )
        } else {
            return Ok(None);
        };
        Ok(Some(Self {
            db,
            sql,
            layout,
            _scratch: scratch,
        }))
    }
    pub fn last_id(&self) -> Result<i64> {
        Ok(self.db.query_row(
            &format!("SELECT coalesce(max(rowid),0) FROM {}", self.layout),
            [],
            |r| r.get(0),
        )?)
    }
    /// Visit one page after a row. Return the last row seen, if any.
    pub fn read(
        &self,
        after: i64,
        until: i64,
        initial: (i64, i64),
        mut visit: impl FnMut(i64, Event) -> Result<()>,
    ) -> Result<Option<i64>> {
        let mut stmt = self.db.prepare_cached(&self.sql)?;
        let mut rows = stmt.query([after, until, PAGE])?;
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
            let updated = row.get::<_, i64>(4).ok().or_else(|| {
                data.get("time")
                    .and_then(|t| t.get("completed"))
                    .and_then(Value::as_i64)
            });
            let historical = id <= initial.0
                && (initial.1 < 0 || updated.is_some_and(|ms| ms > 0 && ms < initial.1));
            let role = kind
                .as_deref()
                .or_else(|| data.get("role").and_then(Value::as_str));
            if role == Some("assistant")
                && data
                    .get("time")
                    .and_then(|t| t.get("completed"))
                    .is_none_or(Value::is_null)
                && (kind.is_some() || data.get("time").is_some())
            {
                visit(id, Event::Pending)?;
                last = Some(id);
                continue;
            }
            if historical {
                visit(id, Event::Skip)?;
                last = Some(id);
                continue;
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
            visit(id, Event::Complete(Value::Object(data).to_string()))?;
            last = Some(id);
        }
        Ok(last)
    }
}
