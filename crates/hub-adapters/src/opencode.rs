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
/// SQLite immutable snapshots avoid acquiring vendor locks or creating sidecars.
/// Newly committed WAL rows become visible after the vendor checkpoints them.
pub fn read(
    path: &Path,
    after: i64,
    mut visit: impl FnMut(i64, String) -> Result<()>,
) -> Result<()> {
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
    let mut stmt = match db.prepare(
        "SELECT rowid,session_id,data FROM message WHERE rowid>? ORDER BY rowid LIMIT 1000",
    ) {
        Ok(s) => s,
        Err(rusqlite::Error::SqliteFailure(_, Some(msg))) if msg.starts_with("no such") => {
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    let mut rows = stmt.query([after])?;
    while let Some(row) = rows.next()? {
        let mut data: Value =
            serde_json::from_str(&row.get::<_, String>(2)?).unwrap_or(Value::Null);
        if let Some(obj) = data.as_object_mut() {
            obj.insert("session_id".into(), row.get::<_, String>(1)?.into());
            visit(row.get(0)?, data.to_string())?
        }
    }
    Ok(())
}
