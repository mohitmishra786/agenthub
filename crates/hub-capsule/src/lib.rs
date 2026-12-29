//! Hibernation commits the capsule before releasing any live process.
mod denials;
pub mod egress;
pub mod isolation;
pub mod lease;
pub mod preset;
pub mod skills;
mod watch;
use anyhow::{Result, ensure};
use hub_redact::scrub;
use hub_schema::{HandoffCapsule, HarnessKind, now};
use hub_store::{
    Store,
    rusqlite::{OptionalExtension, params},
};
/// Has to be the first call in `main`, see [`lease::Job`].
pub use memcage_seatbelt::launcher::dispatch;
pub use watch::{Retired, Watch};

use serde_json::{Value, json};
use std::path::Path;

fn init(s: &Store) -> Result<()> {
    s.db.execute_batch("CREATE TABLE IF NOT EXISTS capsules(id TEXT PRIMARY KEY, session TEXT,ts INTEGER,partial INTEGER);")?;
    Ok(())
}
pub fn save(s: &Store, session: &str, c: &HandoffCapsule, partial: bool) -> Result<String> {
    init(s)?;
    let body = scrub(&serde_json::to_string(c)?);
    // Together, so that nobody deletes the text of an equal capsule in between.
    s.batch(|| {
        let id = s.put(&body)?;
        s.db.execute(
            "INSERT OR REPLACE INTO capsules VALUES(?,?,?,?)",
            params![id, hub_redact::clean(session), now(), partial],
        )?;
        Ok(id)
    })
}
/// All capsules, the latest first.
pub fn list(s: &Store) -> Result<Vec<Value>> {
    init(s)?;
    let mut stmt =
        s.db.prepare("SELECT id,session,ts,partial FROM capsules ORDER BY ts DESC,id")?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, bool>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(id, session, ts, partial)| {
            // A damaged capsule can still be listed and deleted.
            let goal = read(s, &id).map_or("unreadable".into(), |c| c.goal);
            let goal: String = goal.chars().take(200).collect();
            Ok(json!({"id":id,"session":session,"timestamp":ts,"partial":partial,"goal":goal}))
        })
        .collect()
}
/// Deletes one capsule, named by its ID or the start of it. Its evidence stays in the
/// archive for as long as the records it belongs to.
pub fn delete(s: &Store, key: &str) -> Result<String> {
    init(s)?;
    ensure!(
        key.len() >= 6 && key.bytes().all(|b| b.is_ascii_hexdigit()),
        "name a capsule by at least 6 characters of its ID"
    );
    s.batch(|| {
        let ids =
            s.db.prepare("SELECT id FROM capsules WHERE id LIKE ?||'%' LIMIT 2")?
                .query_map([key], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
        let [id] = ids.as_slice() else {
            anyhow::bail!(
                if ids.is_empty() {
                    "there is no capsule {key}"
                } else {
                    "several capsules start with {key}"
                }
                .replace("{key}", key)
            );
        };
        s.db.execute("DELETE FROM capsules WHERE id=?", [id])?;
        s.discard(id)?;
        Ok(id.clone())
    })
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
/// The session that a harness worked on in a folder since some moment.
pub fn latest(s: &Store, kind: HarnessKind, dir: &Path, since: i64) -> Result<Option<String>> {
    Ok(s.db
        .query_row(
            "SELECT records.session FROM records JOIN session_info USING(session)
             WHERE records.origin=? AND project=? AND ts>=? ORDER BY records.id DESC LIMIT 1",
            params![kind.name(), hub_trace::repo(dir), since],
            |r| r.get(0),
        )
        .optional()?)
}
pub fn snapshot(
    s: &Store,
    root: &Path,
    session: &str,
    goal: &str,
    partial: bool,
) -> Result<String> {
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
            packet: None,
        },
        partial,
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listed_and_deleted_by_a_short_name() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let one = snapshot(&db, t.path(), "a", "first goal", true)?;
        let two = snapshot(&db, t.path(), "b", "second goal", true)?;
        assert_eq!(list(&db)?.len(), 2);
        for key in ["", "abc", "%%%%%%", "ffffffffffff"] {
            assert!(delete(&db, key).is_err(), "{key}");
        }
        assert_eq!(delete(&db, &one[..12])?, one);
        assert!(read(&db, &one).is_err() && db.get(&one).is_err());
        let left = list(&db)?;
        assert_eq!(
            (&left[0]["id"], &left[0]["goal"]),
            (&json!(two), &json!("second goal"))
        );
        // Text that something else refers to stays.
        db.cache("page", &scrub(std::str::from_utf8(&db.get(&two)?)?), 60)?;
        delete(&db, &two)?;
        assert!(db.get(&two).is_ok() && list(&db)?.is_empty());
        Ok(())
    }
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
