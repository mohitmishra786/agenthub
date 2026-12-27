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
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    let compatible:bool=db.query_row("SELECT count(*)=2 FROM pragma_table_info('message') WHERE name IN ('session_id','data') AND EXISTS (SELECT 1 FROM pragma_table_list WHERE name='message' AND type='table' AND wr=0)",[],|r|r.get(0))?;
    if !compatible {
        return Ok(());
    }
    let mut stmt = db.prepare("SELECT rowid,session_id,data FROM message WHERE rowid>? AND typeof(session_id)='text' AND typeof(data)='text' ORDER BY rowid LIMIT 1000")?;
    let mut rows = stmt.query([after])?;
    while let Some(row) = rows.next()? {
        let (Ok(session), Ok(text)) = (row.get::<_, String>(1), row.get::<_, String>(2)) else {
            continue;
        };
        let Ok(mut data) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(obj) = data.as_object_mut() {
            obj.insert("session_id".into(), session.into());
            visit(row.get(0)?, data.to_string())?
        }
    }
    Ok(())
}
