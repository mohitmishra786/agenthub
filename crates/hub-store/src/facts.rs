//! What agents and the hub itself did, for `ah telemetry`. Every row has a key, so
//! that reading a log again changes nothing.
use super::*;
use hub_schema::AuthMode;

/// Milliseconds since 1970.
pub fn millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}
/// What is known about a call of a tool. Its call and its result arrive apart.
#[derive(Default)]
pub struct ToolCall<'a> {
    pub key: &'a str,
    pub session: &'a str,
    pub origin: &'a str,
    pub tool: Option<&'a str>,
    pub role: i64,
    pub started: Option<i64>,
    pub ended: Option<i64>,
    pub ms: Option<i64>,
    pub ok: Option<bool>,
    pub exact: bool,
}
pub struct ModelUsage<'a> {
    pub key: &'a str,
    pub session: &'a str,
    pub origin: &'a str,
    pub model: &'a str,
    pub ts: Option<i64>,
    pub fresh: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub output: i64,
}
/// A program under supervision.
#[derive(Clone, Debug, Default)]
pub struct Run {
    /// `agent` or `browser`. Others are not recorded.
    pub kind: &'static str,
    pub name: String,
    pub project: Option<String>,
    pub account: Option<(AuthMode, Option<String>)>,
    pub depth: u32,
}
pub struct RunEnd<'a> {
    pub peak_mb: Option<u64>,
    pub soft_limits: u32,
    pub pressure_warnings: u32,
    pub end: &'a str,
    pub code: Option<i32>,
}
impl Store {
    pub fn tool_call(&self, c: &ToolCall) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO tool_calls VALUES(?1,?2,?3,?4,?5,?6,?7,coalesce(?8,?7-?6),?9,?10)
                 ON CONFLICT(key) DO UPDATE SET
                   tool=coalesce(excluded.tool,tool), role=max(role,excluded.role),
                   started=coalesce(started,excluded.started), ended=coalesce(ended,excluded.ended),
                   ok=coalesce(excluded.ok,ok), exact=max(exact,excluded.exact),
                   ms=CASE WHEN excluded.exact OR (NOT exact AND excluded.ms IS NOT NULL) THEN excluded.ms
                      WHEN exact THEN ms
                      ELSE coalesce(ms,max(0,coalesce(ended,excluded.ended)-coalesce(started,excluded.started))) END",
            )?
            .execute(params![
                c.key, c.session, c.origin, c.tool, c.role, c.started, c.ended, c.ms, c.ok, c.exact
            ])?;
        Ok(())
    }
    /// Rows of one response repeat its usage, and the last ones have all of the output.
    pub fn model_usage(&self, u: &ModelUsage) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO model_usage VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(key) DO UPDATE SET
                   fresh=max(fresh,excluded.fresh), cache_read=max(cache_read,excluded.cache_read),
                   cache_write=max(cache_write,excluded.cache_write), output=max(output,excluded.output)",
            )?
            .execute(params![
                u.key, u.session, u.origin, u.model, u.ts, u.fresh, u.cache_read, u.cache_write, u.output
            ])?;
        Ok(())
    }
    pub fn session_project(&self, session: &str, origin: &str, project: &str) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO session_info(session,origin,project) VALUES(?,?,?)
                 ON CONFLICT(session) DO UPDATE SET project=coalesce(project,excluded.project)",
            )?
            .execute(params![session, origin, project])?;
        Ok(())
    }
    /// The account of a session. What `ah` selected is more certain than its log, which
    /// is not able to name a profile.
    pub fn session_account(
        &self,
        session: &str,
        origin: &str,
        mode: AuthMode,
        profile: Option<&str>,
        selected: bool,
    ) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO session_info(session,origin,auth_mode,profile,source) VALUES(?,?,?,?,?)
                 ON CONFLICT(session) DO UPDATE SET auth_mode=excluded.auth_mode,
                   profile=excluded.profile, source=excluded.source WHERE excluded.source>=source",
            )?
            .execute(params![
                session,
                origin,
                mode.name(),
                profile,
                1 + i64::from(selected)
            ])?;
        Ok(())
    }
    pub fn run_started(&self, id: &str, run: &Run, soft_mb: u64, hard_mb: u64) -> Result<()> {
        let (mode, profile) = match &run.account {
            Some((mode, profile)) => (Some(mode.name()), profile.as_deref()),
            None => (None, None),
        };
        self.db.execute(
            "INSERT INTO runs(id,kind,name,project,auth_mode,profile,depth,started,soft_mb,hard_mb)
             VALUES(?,?,?,?,?,?,?,?,?,?)",
            params![
                id,
                run.kind,
                run.name,
                run.project,
                mode,
                profile,
                run.depth,
                millis(),
                soft_mb as i64,
                hard_mb as i64
            ],
        )?;
        Ok(())
    }
    pub fn run_ended(&self, id: &str, e: &RunEnd) -> Result<()> {
        self.db.execute(
            "UPDATE runs SET ended=?,peak_mb=?,soft_limits=?,pressure_warnings=?,end=?,code=? WHERE id=?",
            params![
                millis(),
                e.peak_mb.map(|n| n as i64),
                e.soft_limits,
                e.pressure_warnings,
                e.end,
                e.code,
                id
            ],
        )?;
        Ok(())
    }
    /// Records how long something in the hub took.
    pub fn timing(
        &self,
        kind: &str,
        name: &str,
        detail: Option<&str>,
        elapsed: Duration,
        ok: bool,
    ) -> Result<()> {
        self.db.execute(
            "INSERT INTO timings VALUES(?,?,?,?,?,?)",
            params![
                millis(),
                kind,
                name,
                detail,
                elapsed.as_secs_f64() * 1000.0,
                ok
            ],
        )?;
        Ok(())
    }
}
/// Deletes what is older than the records that are kept.
pub(super) fn expire(tx: &Connection, cutoff: i64) -> Result<()> {
    let cutoff = cutoff.saturating_mul(1000);
    for sql in [
        "DELETE FROM tool_calls WHERE coalesce(ended,started)<?",
        "DELETE FROM model_usage WHERE ts<?",
        "DELETE FROM runs WHERE ended<?",
        "DELETE FROM timings WHERE ts<?",
        "DELETE FROM edges WHERE ts<?",
        "DELETE FROM signals WHERE ts<?",
        "DELETE FROM signal_sessions WHERE updated<?",
        "DELETE FROM summaries WHERE ts<?",
    ] {
        tx.execute(sql, [cutoff])?;
    }
    tx.execute_batch(
        "DELETE FROM session_info WHERE NOT EXISTS(SELECT 1 FROM tool_calls t WHERE t.session=session_info.session)
           AND NOT EXISTS(SELECT 1 FROM records r WHERE r.session=session_info.session)",
    )?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn call_and_result_meet_in_any_order() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let base = |key| ToolCall {
            key,
            session: "s",
            origin: "claude",
            ..Default::default()
        };
        let row = |key: &str| -> Result<(Option<String>, Option<i64>, Option<bool>)> {
            Ok(db.db.query_row(
                "SELECT tool,ms,ok FROM tool_calls WHERE key=?",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        };
        for (key, order) in [("a", [0, 1, 0]), ("b", [1, 0, 1])] {
            for step in order {
                db.tool_call(&match step {
                    0 => ToolCall {
                        tool: Some("Bash"),
                        started: Some(100),
                        ..base(key)
                    },
                    _ => ToolCall {
                        ended: Some(350),
                        ok: Some(false),
                        ..base(key)
                    },
                })?;
            }
            assert_eq!(row(key)?, (Some("Bash".into()), Some(250), Some(false)));
        }
        // The time without the wait for a permission wins, before and after the log.
        for order in [[0, 1], [1, 0]] {
            let key = if order[0] == 0 { "c" } else { "d" };
            for step in order {
                db.tool_call(&match step {
                    0 => ToolCall {
                        ms: Some(7),
                        exact: true,
                        ..base(key)
                    },
                    _ => ToolCall {
                        started: Some(1),
                        ended: Some(900),
                        ..base(key)
                    },
                })?;
            }
            assert_eq!(row(key)?.1, Some(7));
        }
        Ok(())
    }
    #[test]
    fn selected_accounts_win() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let get = || -> Result<(String, Option<String>, Option<String>)> {
            Ok(db.db.query_row(
                "SELECT auth_mode,profile,project FROM session_info",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        };
        db.session_account("s", "claude", AuthMode::Subscription, None, false)?;
        db.session_project("s", "claude", "p")?;
        assert_eq!(get()?, ("subscription".into(), None, Some("p".into())));
        db.session_account("s", "claude", AuthMode::Api, Some("work"), true)?;
        db.session_account("s", "claude", AuthMode::Subscription, None, false)?;
        assert_eq!(
            get()?,
            ("api_key".into(), Some("work".into()), Some("p".into()))
        );
        Ok(())
    }
}
