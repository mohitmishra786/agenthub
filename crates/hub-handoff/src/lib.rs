//! Handoffs between agents. A packet is compiled from the log of a session, the store
//! and Git, for any reader, and also when the agent itself cannot answer any more.
mod deliver;
pub mod digest;
mod ends;
mod packet;
pub use deliver::{Saved, copy, place, save_file, whole};
pub use hub_ingest::CHECKPOINTS;
pub use packet::{PLACE, Packet, Request, compile};

use anyhow::{Context, Result, ensure};
use hub_schema::{Config, HandoffCapsule};
pub use hub_store::Session;
use hub_store::Store;
use std::{path::Path, time::Duration};

/// About how many tokens a text has. Models differ, so this is on the high side.
pub fn tokens(s: &str) -> usize {
    s.len() * 10 / 33
}
/// A time of this machine, from milliseconds since 1970.
fn local(ms: i64) -> libc::tm {
    let seconds = (ms.div_euclid(1000)) as libc::time_t;
    // SAFETY: both pointers are valid for the call, and all zeros is a valid `tm`.
    unsafe {
        let mut tm = std::mem::zeroed();
        libc::localtime_r(&seconds, &mut tm);
        tm
    }
}
/// Such as 2026-12-30 09:41.
pub fn clock(ms: i64) -> String {
    let t = local(ms);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min
    )
}

/// Which session a handoff is about.
#[derive(Debug, Clone, Copy, Default)]
pub struct Choice<'a> {
    /// Its identifier, or the start of it.
    pub session: Option<&'a str>,
    /// The latest one of a harness.
    pub last: Option<&'a str>,
}
/// Finds the session. Without a choice it is the latest one of the project.
pub fn find(db: &Store, root: &Path, choice: Choice) -> Result<Option<Session>> {
    if let Some(id) = choice.session {
        let id = hub_redact::identity(id);
        if let Some(s) = db.session(&id)? {
            return Ok(Some(s));
        }
        // Sessions that were archived before there were signals.
        if db.signals_pending(Some(&id))?.is_some() {
            hub_ingest::tail::recover(db, &id, None)?;
            return db.session(&id);
        }
        ensure!(
            id.len() >= 6,
            "name a session by at least 6 characters of its ID"
        );
        let mut found = db.sessions_like(&id)?;
        ensure!(found.len() < 2, "several sessions start with {id}");
        return found.pop().map(Some).with_context(|| {
            format!("there is no session {id}. `ah handoff --list` shows the latest ones")
        });
    }
    db.signals_missing()?;
    let origin = choice
        .last
        .map(|h| {
            Ok::<_, anyhow::Error>(match h {
                "antigravity" | "agy" => "gemini",
                h => hub_schema::HarnessKind::parse(h)?.name(),
            })
        })
        .transpose()?;
    let repo = hub_trace::repo(root);
    let here = |project| -> Result<Option<Session>> {
        let known = db.latest_sessions(origin, project, 1)?.pop();
        // One that still waits can be later.
        let waiting: Option<String> = {
            use hub_store::rusqlite::{OptionalExtension, params};
            db.db
                .query_row(
                    "SELECT p.session FROM signal_pending p JOIN session_info i USING(session)
                     WHERE (?1 IS NULL OR i.origin=?1) AND (?2 IS NULL OR i.project=?2)
                       AND (SELECT max(ts) FROM records r WHERE r.session=p.session)*1000>?3
                     ORDER BY (SELECT max(id) FROM records r WHERE r.session=p.session) DESC LIMIT 1",
                    params![origin, project, known.as_ref().map_or(0, |s| s.updated)],
                    |r| r.get(0),
                )
                .optional()?
        };
        match waiting {
            Some(id) => {
                hub_ingest::tail::recover(db, &id, None)?;
                db.session(&id)
            }
            None => Ok(known),
        }
    };
    let found = here(Some(&repo))?;
    match (found, choice.last) {
        // The named harness worked elsewhere.
        (None, Some(_)) => here(None),
        (found, _) => Ok(found),
    }
}
/// Reads what a session wrote since the last pass over all logs. Returns whether it had
/// to be read from the archive first.
pub fn refresh(db: &Store, s: &Session) -> Result<bool> {
    hub_ingest::tail::catch_up(db, s, Duration::from_millis(15))
}
/// Saves the handoff of a session that has reached a limit, once for each time. This
/// needs no model, so it also works when the account has nothing left.
pub fn shadow(
    db: &Store,
    cfg: &Config,
    session: Option<Session>,
    root: &Path,
    at: i64,
) -> Result<Option<Saved>> {
    // The log knows the moment better than the screen.
    let known = session.as_ref().and_then(|s| s.limited);
    let at = known.filter(|t| (t - at).abs() < 600_000).unwrap_or(at);
    let goal = session
        .is_none()
        .then_some("Continue the work of an agent that reached its limit here");
    let mut request = Request {
        session,
        goal,
        root: root.into(),
        only_root: false,
    };
    let (packet, _) = current(db, cfg, &mut request)?;
    deliver::save_at(cfg, &packet, Some(at))
}
/// Does this for all sessions that stopped within the last minutes, also for those that
/// were not started by `ah`.
pub fn shadows(cfg: &Config) -> Result<()> {
    let db = Store::open(&cfg.home)?;
    for s in db.limited_since(hub_store::millis() - 600_000)? {
        let (at, root) = (s.limited.unwrap_or_default(), s.cwd.clone());
        let root = root.map_or_else(|| cfg.home.clone(), Into::into);
        shadow(&db, cfg, Some(s), &root, at)?;
    }
    Ok(())
}
/// The packet of a session with its very latest turns. Also tells whether the session
/// had to be read from the archive first, which takes longer.
pub fn current(db: &Store, cfg: &Config, r: &mut Request) -> Result<(Packet, bool)> {
    let mut slow = false;
    if let Some(s) = &r.session {
        slow = refresh(db, s)?;
        r.session = db.session(&s.id)?.or(r.session.take());
    }
    Ok((compile(db, cfg, r)?, slow))
}
/// The session that an agent in a folder has worked on since some moment. Its log may be
/// newer than the last pass over all logs.
pub fn session_in(
    db: &Store,
    cfg: &Config,
    kind: hub_schema::HarnessKind,
    dir: &Path,
    since: i64,
) -> Result<Option<Session>> {
    let find = || {
        let id = hub_capsule::latest(db, kind, dir, since)?;
        id.map_or(Ok(None), |id| {
            find(
                db,
                dir,
                Choice {
                    session: Some(&id),
                    last: None,
                },
            )
        })
    };
    if let Some(found) = find()? {
        return Ok(Some(found));
    }
    let mut cfg = cfg.clone();
    cfg.prune = false;
    hub_ingest::tail::recent(&cfg, db, kind, Duration::from_millis(100))?;
    find()
}
/// Keeps a packet as a capsule, which every agent can read through the hub.
pub fn save_capsule(db: &Store, p: &Packet, partial: bool) -> Result<String> {
    let session = p.session.as_ref().map_or("manual", |s| &s.id);
    let place = "the `capsule_read` tool of agenthub returns it with `full` set to true";
    hub_capsule::save(
        db,
        session,
        &HandoffCapsule {
            goal: p.goal.clone(),
            vcs_diff: p.diff.clone().unwrap_or_default(),
            last_test_error: p.last_error.clone(),
            dead_ends: p.dead_ends.clone(),
            blob_refs: p.blobs.clone(),
            packet: Some(p.text.replace(PLACE, place)),
        },
        partial,
    )
}
#[cfg(test)]
mod tests;
