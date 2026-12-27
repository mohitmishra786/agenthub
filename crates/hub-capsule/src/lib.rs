//! Hibernation commits the capsule before releasing any live process.
pub mod lease;
use anyhow::{Result, ensure};
use hub_redact::scrub;
use hub_schema::{HandoffCapsule, now};
use hub_store::{
    Store,
    rusqlite::{OptionalExtension, params},
};
use memcage_core::{LeaseHandle, PressureLevel, WatchdogCallback};
use std::path::Path;
use tokio::sync::mpsc;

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
pub struct Watch(pub mpsc::Sender<Option<String>>);
impl WatchdogCallback for Watch {
    fn on_pressure(&self, p: PressureLevel) {
        if p != PressureLevel::Normal {
            let _ = self.0.try_send(None);
        }
    }
    fn on_soft_limit(&self, l: &LeaseHandle) {
        let _ = self.0.try_send(Some(l.lease_id.clone()));
    }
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
    #[test]
    fn pressure_delivery() {
        let (tx, mut rx) = mpsc::channel(1);
        let w = Watch(tx);
        w.on_pressure(PressureLevel::Normal);
        assert!(rx.try_recv().is_err());
        w.on_pressure(PressureLevel::Warning);
        assert_eq!(rx.try_recv(), Ok(None));
    }
}
