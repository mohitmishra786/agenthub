use anyhow::Result;

use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde_json::Value;
use std::{
    io::BufReader,
    path::{Path, PathBuf},
};
pub fn extract(v: &Value) -> (String, &Value) {
    (
        super::session(&v["info"]),
        v.pointer("/info/tokens").unwrap_or(&v["tokens"]),
    )
}
/// Rows visited by one call, which bounds the transaction of the caller.
const PAGE: i64 = 200;

/// Larger messages are shortened while they are read.
const MAX_ROW: usize = 4 * 1024 * 1024;
/// Bytes kept of the parts of such a message.
const PARTS: usize = 1024 * 1024;

/// Do not publish usage before an assistant response completes.
pub enum Event {
    Complete {
        text: String,
        truncated: bool,
        /// Where the session runs.
        folder: Option<PathBuf>,
    },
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
        let scratch = super::snapshot::capture(path)?;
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
        let mut folder = "NULL";
        for (table, sql) in [
            (
                "session",
                "(SELECT directory FROM session WHERE id=m.session_id)",
            ),
            (
                "session_v2",
                "(SELECT directory FROM session_v2 WHERE id=m.session_id)",
            ),
        ] {
            if has(table, &["id", "directory"])? {
                folder = sql;
            }
        }
        let data = format!("CASE WHEN octet_length(data)<{MAX_ROW} THEN data END");
        let text = "typeof(session_id)='text' AND typeof(data)='text' ORDER BY rowid LIMIT ?";
        let (layout, sql) = if has(
            "session_message",
            &["id", "session_id", "type", "data", "time_updated"],
        )? {
            let parts = if has("session_part", &["message_id", "ordinal", "data"])? {
                format!(
                    "CASE WHEN (SELECT total(octet_length(data)) FROM session_part
                        WHERE message_id=m.id)+octet_length(data)<{MAX_ROW}
                     THEN (SELECT json_group_array(json(data)) FROM (SELECT data FROM session_part
                        WHERE message_id=m.id AND json_valid(data) ORDER BY ordinal))
                     ELSE 0 END"
                )
            } else {
                "NULL".to_owned()
            };
            (
                "session_message",
                format!(
                    "SELECT rowid,session_id,{data},type,time_updated,{parts},{folder}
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
                    "SELECT rowid,session_id,{data},NULL,{timestamp},NULL,{folder} FROM message m WHERE rowid>? AND rowid<=? AND {text}"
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
    /// Reads a large value piece by piece.
    fn shortened(&self, table: &str, id: i64) -> Result<String> {
        let blob = self.db.blob_open("main", table, "data", id, true)?;
        super::shorten::document(&mut BufReader::new(blob))
    }
    /// The parts of a large message, shortened, up to a limit for all of them.
    fn parts(&self, message: i64) -> Result<Vec<Value>> {
        let mut rows = self.db.prepare_cached(
            "SELECT rowid FROM session_part WHERE typeof(data)='text' AND message_id=
             (SELECT id FROM session_message WHERE rowid=?) ORDER BY ordinal",
        )?;
        let mut parts = vec![];
        let mut size = 0;
        for id in rows.query_map([message], |r| r.get(0))? {
            let Ok(text) = self.shortened("session_part", id?) else {
                continue;
            };
            size += text.len();
            if size > PARTS {
                break;
            }
            parts.extend(serde_json::from_str::<Value>(&text));
        }
        Ok(parts)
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
            let (Ok(session), Ok(text)) =
                (row.get::<_, String>(1), row.get::<_, Option<String>>(2))
            else {
                last = Some(id);
                continue;
            };
            let mut truncated = text.is_none();
            let text = text.map_or_else(|| self.shortened(self.layout, id), Ok);
            let Ok(Value::Object(mut data)) =
                text.and_then(|text| Ok(serde_json::from_str(&text)?))
            else {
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
            let parts = match row.get_ref(5)? {
                ValueRef::Text(parts) => serde_json::from_slice(parts).unwrap_or_default(),
                ValueRef::Integer(_) => {
                    truncated = true;
                    self.parts(id)?
                }
                _ => vec![],
            };
            if !parts.is_empty() {
                data.insert("content".into(), parts.into());
            }
            data.insert("session_id".into(), session.into());
            let folder: Option<String> = row.get(6).unwrap_or_default();
            visit(
                id,
                Event::Complete {
                    text: Value::Object(data).to_string(),
                    truncated,
                    folder: folder.map(Into::into),
                },
            )?;
            last = Some(id);
        }
        Ok(last)
    }
}
