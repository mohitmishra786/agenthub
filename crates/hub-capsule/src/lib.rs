//! Hibernation commits the capsule before releasing any live process.
mod denials;
pub mod isolation;
pub mod lease;
pub mod preset;
mod watch;
use anyhow::{Result, ensure};
use hub_redact::scrub;
use hub_schema::{HandoffCapsule, now};
use hub_store::{
    Store,
    rusqlite::{OptionalExtension, params},
};
/// Has to be the first call in `main`, see [`lease::Job`].
pub use memcage_seatbelt::launcher::dispatch;
pub use watch::{Retired, Watch};

use std::path::Path;

fn init(s: &Store) -> Result<()> {
    s.db.execute_batch("CREATE TABLE IF NOT EXISTS capsules(id TEXT PRIMARY KEY, session TEXT,ts INTEGER,partial INTEGER);")?;
    Ok(())
}
pub fn save(s: &Store, session: &str, c: &HandoffCapsule, partial: bool) -> Result<String> {
    init(s)?;
    let body = scrub(&serde_json::to_string(c)?);
    let id = s.put(&body)?;
    s.db.execute(
        "INSERT OR REPLACE INTO capsules VALUES(?,?,?,?)",
        params![id, hub_redact::clean(session), now(), partial],
    )?;
    Ok(id)
}
pub fn read(s: &Store, id: &str) -> Result<HandoffCapsule> {
    init(s)?;
    ensure!(
        s.db.prepare("SELECT 1 FROM capsules WHERE id=?")?
            .exists([id])?,
        "unknown capsule"
    );
    Ok(serde_json::from_slice(&s.get(id)?)?)
}
pub fn snapshot(
    s: &Store,
    root: &Path,
    session: &str,
    goal: &str,
    partial: bool,
) -> Result<String> {
    hub_trace::init(s)?;
    let diff = match hub_trace::diff(root) {
        Ok(v) => v,
        Err(_) if partial => String::new(),
        Err(e) => return Err(e),
    };
    let last_test_error =
        s.db.query_row("SELECT error FROM cards WHERE session=?", [session], |r| {
            r.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten();
    let mut stmt =
        s.db.prepare("SELECT blob FROM records WHERE session=? ORDER BY id DESC LIMIT 32")?;
    let blob_refs = stmt
        .query_map([session], |r| r.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    let mut dead_ends = vec![];
    for id in &blob_refs {
        let v: serde_json::Value = serde_json::from_slice(&s.get(id)?).unwrap_or_default();
        if let Some(reason) = v["dead_end"].as_str() {
            dead_ends.push(reason.into())
        }
    }
    save(
        s,
        session,
        &HandoffCapsule {
            goal: goal.into(),
            vcs_diff: diff,
            last_test_error,
            dead_ends,
            blob_refs,
        },
        partial,
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_and_scrubbed() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let id = snapshot(&db, t.path(), "one", "token=secret", true)?;
        assert_eq!(id, snapshot(&db, t.path(), "one", "token=secret", true)?);
        assert!(!read(&db, &id)?.goal.contains("secret"));
        assert!(snapshot(&db, t.path(), "one", "goal", false).is_err());
        Ok(())
    }
}
