//! What handoffs are made of: prompts, answers, commands with their failures, and how
//! much of the limits is used. All texts were scrubbed before they arrive here.
use super::*;

const TABLES: &str = include_str!("signals.sql");
/// Records of these origins have signals.
const HARNESSES: &str = "('claude','codex','gemini','opencode')";

pub(super) fn initialize(db: &Connection) -> Result<()> {
    let known = db
        .prepare("SELECT 1 FROM sqlite_master WHERE name='summaries_session'")?
        .exists([])?;
    if !known {
        db.execute_batch(TABLES)?;
    }
    Ok(())
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Prompt,
    Reply,
    Recap,
    Call,
    Limit,
}
impl Kind {
    fn of(n: i64) -> Self {
        [
            Self::Prompt,
            Self::Reply,
            Self::Recap,
            Self::Call,
            Self::Limit,
        ][n.clamp(0, 4) as usize]
    }
}
#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    /// Order of signals with the same time.
    pub id: i64,
    pub ts: i64,
    pub kind: Kind,
    pub tool: Option<String>,
    pub body: Option<String>,
    pub ok: Option<bool>,
    pub code: Option<i64>,
    pub detail: Option<String>,
    /// Identifier of the archived record that shows it.
    pub blob: Option<String>,
}
impl Signal {
    pub fn new(ts: i64, kind: Kind) -> Self {
        Self {
            id: 0,
            ts,
            kind,
            tool: None,
            body: None,
            ok: None,
            code: None,
            detail: None,
            blob: None,
        }
    }
}
/// What was seen of a session while its log was read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Seen {
    pub cwd: Option<String>,
    pub first: i64,
    pub last: i64,
    pub context: Option<f64>,
    pub limited: Option<i64>,
}
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Session {
    pub id: String,
    pub origin: String,
    pub cwd: Option<String>,
    pub started: i64,
    pub updated: i64,
    pub context: Option<f64>,
    pub limited: Option<i64>,
    pub log: Option<String>,
    pub source: Option<String>,
}
/// How much of the limits of an account is used, in percent.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Limits {
    pub five: Option<f64>,
    pub five_reset: Option<i64>,
    pub week: Option<f64>,
    pub week_reset: Option<i64>,
    /// When this was known, in milliseconds since 1970.
    pub ts: i64,
    /// When the account last reached a limit.
    pub limited: Option<i64>,
}
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub session: String,
    pub ts: i64,
    pub upto: i64,
    pub step: Option<i64>,
    pub model: String,
    pub body: String,
    /// Identifies the state of the repository at that time.
    pub diff: Option<String>,
    pub tokens: i64,
    pub ms: i64,
}
const SESSION: &str =
    "SELECT session,origin,cwd,started,updated,context,limited,log,source FROM signal_sessions";
fn session(r: &rusqlite::Row) -> rusqlite::Result<Session> {
    Ok(Session {
        id: r.get(0)?,
        origin: r.get(1)?,
        cwd: r.get(2)?,
        started: r.get(3)?,
        updated: r.get(4)?,
        context: r.get(5)?,
        limited: r.get::<_, Option<i64>>(6)?.filter(|t| *t > 0),
        log: r.get(7)?,
        source: r.get(8)?,
    })
}
fn signal(r: &rusqlite::Row) -> rusqlite::Result<Signal> {
    Ok(Signal {
        id: r.get(0)?,
        ts: r.get(1)?,
        kind: Kind::of(r.get(2)?),
        tool: r.get(3)?,
        body: r.get(4)?,
        ok: r.get(5)?,
        code: r.get(6)?,
        detail: r.get(7)?,
        blob: r.get(8)?,
    })
}
impl Store {
    /// Adds a signal, or the result to its call. The key names it, so reading a log
    /// again changes nothing.
    pub fn signal(&self, session: &str, key: &str, s: &Signal) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO signals(key,session,ts,kind,tool,body,ok,code,detail,blob)
                 VALUES(?,?,?,?,?,?,?,?,?,unhex(?))
                 ON CONFLICT(key) DO UPDATE SET ts=min(ts,excluded.ts), tool=coalesce(tool,excluded.tool),
                   body=coalesce(body,excluded.body), ok=coalesce(excluded.ok,ok),
                   code=coalesce(excluded.code,code), detail=coalesce(excluded.detail,detail), blob=coalesce(excluded.blob,blob)",
            )?
            .execute(params![
                &blake3::hash(format!("{session}:{key}").as_bytes()).as_bytes()[..16],
                session,
                s.ts,
                s.kind as i64,
                s.tool,
                s.body,
                s.ok,
                s.code,
                s.detail,
                s.blob
            ])?;
        Ok(())
    }
    pub fn seen(&self, id: &str, origin: &str, s: &Seen, log: Option<(&str, &str)>) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO signal_sessions VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(session) DO UPDATE SET
                   cwd=coalesce(cwd,excluded.cwd), started=min(started,excluded.started),
                   context=CASE WHEN excluded.updated>=updated THEN coalesce(excluded.context,context) ELSE context END,
                   updated=max(updated,excluded.updated),
                   limited=max(coalesce(limited,0),coalesce(excluded.limited,0)),
                   log=coalesce(excluded.log,log), source=coalesce(excluded.source,source)",
            )?
            .execute(params![
                id,
                origin,
                s.cwd,
                s.first,
                s.last,
                s.context,
                s.limited,
                log.map(|l| l.0),
                log.map(|l| l.1)
            ])?;
        Ok(())
    }
    /// How full the context window of a known session is, in percent.
    pub fn context_seen(&self, session: &str, used: Option<f64>) -> Result<()> {
        self.db.execute(
            "UPDATE signal_sessions SET context=coalesce(?,context) WHERE session=?",
            params![used, session],
        )?;
        Ok(())
    }
    /// Newer numbers replace older ones.
    pub fn limits_seen(&self, origin: &str, l: &Limits) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO limits VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(origin) DO UPDATE SET
                   five=CASE WHEN ?6>=ts AND ?2 IS NOT NULL THEN ?2 ELSE five END,
                   five_reset=CASE WHEN ?6>=ts AND ?2 IS NOT NULL THEN ?3 ELSE five_reset END,
                   week=CASE WHEN ?6>=ts AND ?4 IS NOT NULL THEN ?4 ELSE week END,
                   week_reset=CASE WHEN ?6>=ts AND ?4 IS NOT NULL THEN ?5 ELSE week_reset END,
                   limited=nullif(max(coalesce(limited,0),coalesce(?7,0)),0), ts=max(ts,?6)",
            )?
            .execute(params![
                origin,
                l.five,
                l.five_reset,
                l.week,
                l.week_reset,
                l.ts,
                l.limited
            ])?;
        Ok(())
    }
    /// The limits of a harness. Windows that ended since then count as unused.
    pub fn limits(&self, origin: &str) -> Result<Option<Limits>> {
        let found = self
            .db
            .prepare_cached(
                "SELECT five,five_reset,week,week_reset,ts,limited FROM limits WHERE origin=?",
            )?
            .query_row([origin], |r| {
                Ok(Limits {
                    five: r.get(0)?,
                    five_reset: r.get(1)?,
                    week: r.get(2)?,
                    week_reset: r.get(3)?,
                    ts: r.get(4)?,
                    limited: r.get(5)?,
                })
            })
            .optional()?;
        Ok(found.map(|mut l| {
            let now = now();
            if l.five_reset.is_some_and(|t| t <= now) {
                (l.five, l.five_reset) = (Some(0.0), None);
            }
            if l.week_reset.is_some_and(|t| t <= now) {
                (l.week, l.week_reset) = (Some(0.0), None);
            }
            l
        }))
    }
    pub fn session(&self, id: &str) -> Result<Option<Session>> {
        Ok(self
            .db
            .prepare_cached(&format!("{SESSION} WHERE session=?"))?
            .query_row([id], session)
            .optional()?)
    }
    /// Sessions whose identifier starts with `prefix`.
    pub fn sessions_like(&self, prefix: &str) -> Result<Vec<Session>> {
        Ok(self
            .db
            .prepare_cached(&format!(
                "{SESSION} WHERE substr(session,1,length(?1))=?1 ORDER BY updated DESC LIMIT 5"
            ))?
            .query_map([prefix], session)?
            .collect::<Result<_, _>>()?)
    }
    /// The latest sessions, of one harness or project if named.
    pub fn latest_sessions(
        &self,
        origin: Option<&str>,
        project: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Session>> {
        Ok(self
            .db
            .prepare_cached(&format!(
                "{SESSION} s WHERE (?1 IS NULL OR origin=?1) AND (?2 IS NULL OR EXISTS(
                   SELECT 1 FROM session_info i WHERE i.session=s.session AND i.project=?2))
                 ORDER BY updated DESC LIMIT ?3"
            ))?
            .query_map(params![origin, project, limit as i64], session)?
            .collect::<Result<_, _>>()?)
    }
    /// Sessions that reached a limit after some moment.
    pub fn limited_since(&self, ts: i64) -> Result<Vec<Session>> {
        Ok(self
            .db
            .prepare_cached(&format!("{SESSION} WHERE updated>=?1 AND limited>=?1"))?
            .query_map([ts], session)?
            .collect::<Result<_, _>>()?)
    }
    /// Signals of a session in order. `clause` selects them and is never input.
    pub fn signals(
        &self,
        session: &str,
        clause: &'static str,
        limit: usize,
    ) -> Result<Vec<Signal>> {
        let mut found: Vec<Signal> = self
            .db
            .prepare_cached(&format!(
                "SELECT id,ts,kind,tool,body,ok,code,detail,nullif(lower(hex(blob)),'') FROM signals
                 WHERE session=? AND {clause} ORDER BY ts DESC,id DESC LIMIT ?"
            ))?
            .query_map(params![session, limit as i64], signal)?
            .collect::<Result<_, _>>()?;
        found.reverse();
        Ok(found)
    }
    pub fn signal_count(&self, session: &str, since: i64) -> Result<(i64, i64)> {
        Ok(self.db.query_row(
            "SELECT coalesce(sum(kind=0),0),coalesce(sum(kind=1),0) FROM signals WHERE session=? AND ts>? AND kind<2",
            params![session, since],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }
    /// The first prompt of a session.
    pub fn first_prompt(&self, session: &str) -> Result<Option<Signal>> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT id,ts,kind,tool,body,ok,code,detail,nullif(lower(hex(blob)),'') FROM signals
                 WHERE session=? AND kind=0 ORDER BY ts,id LIMIT 1",
            )?
            .query_row([session], signal)
            .optional()?)
    }
    pub fn summarize(&self, s: &Summary) -> Result<()> {
        self.db.execute(
            "INSERT INTO summaries(session,ts,upto,step,model,body,diff,tokens,ms) VALUES(?,?,?,?,?,?,?,?,?)",
            params![s.session, s.ts, s.upto, s.step, s.model, s.body, s.diff, s.tokens, s.ms],
        )?;
        Ok(())
    }
    pub fn summary(&self, session: &str) -> Result<Option<Summary>> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT session,ts,upto,step,model,body,diff,tokens,ms FROM summaries
                 WHERE session=? ORDER BY ts DESC,id DESC LIMIT 1",
            )?
            .query_row([session], |r| {
                Ok(Summary {
                    session: r.get(0)?,
                    ts: r.get(1)?,
                    upto: r.get(2)?,
                    step: r.get(3)?,
                    model: r.get(4)?,
                    body: r.get(5)?,
                    diff: r.get(6)?,
                    tokens: r.get(7)?,
                    ms: r.get(8)?,
                })
            })
            .optional()?)
    }
    /// Notes which sessions have records without signals: those from before this
    /// version, and those that an older one archived since. Returns their number.
    pub fn signals_missing(&self) -> Result<i64> {
        let last = format!(
            "(SELECT id FROM records WHERE origin IN {HARNESSES} ORDER BY id DESC LIMIT 1)"
        );
        let behind = self
            .db
            .prepare(&format!(
                "SELECT 1 FROM signal_state WHERE covered<coalesce({last},0)"
            ))?
            .exists([])?;
        if behind {
            self.batch(|| {
                self.db.execute(
                    &format!(
                        "INSERT OR IGNORE INTO signal_pending SELECT DISTINCT session FROM records
                         WHERE id>(SELECT covered FROM signal_state) AND origin IN {HARNESSES}"
                    ),
                    [],
                )?;
                self.db
                    .execute(&format!("UPDATE signal_state SET covered={last}"), [])?;
                Ok(())
            })?;
        }
        Ok(self
            .db
            .query_row("SELECT count(*) FROM signal_pending", [], |r| r.get(0))?)
    }
    /// Notes in a batch that all records so far have signals, or wait for them.
    pub fn signals_covered(&self) -> Result<()> {
        self.db
            .prepare_cached(&format!(
                "UPDATE signal_state SET covered=coalesce((SELECT id FROM records
                   WHERE origin IN {HARNESSES} ORDER BY id DESC LIMIT 1),0)"
            ))?
            .execute([])?;
        Ok(())
    }
    /// The latest session that still waits, or the named one if it does.
    pub fn signals_pending(&self, session: Option<&str>) -> Result<Option<String>> {
        let found = self
            .db
            .query_row(
                "SELECT p.session FROM signal_pending p WHERE ?1 IS NULL OR p.session=?1
                 ORDER BY (SELECT max(id) FROM records r WHERE r.session=p.session) DESC LIMIT 1",
                [session],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found)
    }
    pub fn signals_done(&self, session: &str) -> Result<()> {
        self.db
            .execute("DELETE FROM signal_pending WHERE session=?", [session])?;
        Ok(())
    }
    /// The archived records of a session after one of them: number, origin and text.
    pub fn archived(
        &self,
        session: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<(i64, String, String)>> {
        let rows = self
            .db
            .prepare_cached(
                "SELECT id,origin,blob FROM records WHERE session=? AND id>? ORDER BY id LIMIT ?",
            )?
            .query_map(params![session, after, limit as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_older_version_can_use_the_store_in_between() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let add = |offset, session: &str| {
            db.append(Record {
                source: "log",
                offset,
                origin: "claude",
                session,
                tokens_in: 0,
                tokens_out: 0,
                observed: (0, 0),
                truncated: false,
                payload: &scrub("{}"),
            })
        };
        assert_eq!(db.signals_missing()?, 0);
        add(1, "new")?;
        db.signals_covered()?;
        assert_eq!(db.signals_missing()?, 0);
        // 0.4 archives more and knows nothing about signals.
        add(2, "old")?;
        assert_eq!(db.signals_missing()?, 1);
        assert_eq!(db.signals_pending(None)?.as_deref(), Some("old"));
        assert_eq!(db.signals_pending(Some("new"))?, None);
        assert_eq!(db.archived("old", 0, 9)?.len(), 1);
        db.signals_done("old")?;
        assert_eq!(db.signals_missing()?, 0);
        let version: i64 = db.db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        assert_eq!(version, 9);
        Ok(())
    }
    #[test]
    fn results_meet_their_calls_and_limits_end() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let call = Signal {
            tool: Some("Bash".into()),
            body: Some("make".into()),
            ..Signal::new(5, Kind::Call)
        };
        let result = Signal {
            ok: Some(false),
            code: Some(2),
            ..Signal::new(9, Kind::Call)
        };
        for s in [&call, &result, &call] {
            db.signal("s", "id", s)?;
        }
        let all = db.signals("s", "kind=3", 9)?;
        assert_eq!(all.len(), 1);
        assert_eq!(
            (all[0].ts, all[0].ok, all[0].code),
            (5, Some(false), Some(2))
        );
        assert_eq!(all[0].body.as_deref(), Some("make"));
        let l = Limits {
            five: Some(80.0),
            five_reset: Some(now() + 60),
            week: Some(9.0),
            week_reset: Some(now() - 1),
            ts: 10,
            limited: None,
        };
        db.limits_seen("codex", &l)?;
        // An older row, and one that only tells that the limit is reached.
        db.limits_seen(
            "codex",
            &Limits {
                five: Some(1.0),
                ts: 3,
                ..Default::default()
            },
        )?;
        db.limits_seen(
            "codex",
            &Limits {
                ts: 11,
                limited: Some(11),
                ..Default::default()
            },
        )?;
        let known = db.limits("codex")?.unwrap();
        assert_eq!(
            (known.five, known.week, known.limited),
            (Some(80.0), Some(0.0), Some(11))
        );
        Ok(())
    }
}
