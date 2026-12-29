//! Watches how much an agent has left: its limits, its context window and the memory of
//! the Mac. It reads what the harness itself reports and asks no server of a vendor.
use crate::checkpoint::{self, Done, Why};
use anyhow::Result;
use hub_capsule::lease::Meter;
use hub_handoff::Session;
use hub_schema::{Config, Harness, HarnessKind};
use hub_store::{Limits, Store, millis};
use memcage_core::PressureLevel;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

/// Time between two looks at the log. Only its size is read if nothing changed.
const PERIOD: Duration = Duration::from_secs(10);
/// Antigravity answers over the network.
const ANTIGRAVITY: Duration = Duration::from_secs(300);

/// What is known about an agent.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reading {
    pub limits: Option<Limits>,
    /// Percent of the context window.
    pub context: Option<f64>,
    pub session: Option<String>,
    /// The account has nothing left right now.
    pub limited: bool,
}
#[derive(Debug, Clone, PartialEq)]
pub enum Sensed {
    Reading(Reading),
    /// The agent stopped at a limit. The handoff is saved in this file already.
    Stopped(Option<PathBuf>),
    Summary(String),
}
/// What the last status line said: the used parts of both limits and of the context.
type Status = [Option<f64>; 3];
/// Wakes all watchers of this process when a status line has news.
fn news() -> &'static watch::Sender<Status> {
    static NEWS: OnceLock<watch::Sender<Status>> = OnceLock::new();
    NEWS.get_or_init(|| watch::channel([None; 3]).0)
}

/// Percentages of the five-hour limit that were passed, highest first.
#[derive(Debug, Default)]
struct Steps {
    /// The highest one that needs no summary any more, and the end of its window.
    done: Option<(u8, Option<i64>)>,
    full: bool,
    strained: bool,
}
impl Steps {
    /// Why a summary is due, if it is. What was used up before the agent started counts
    /// as done.
    fn due(&mut self, cfg: &Config, r: &Reading, strained: bool) -> Option<Why> {
        let (five, reset) = r.limits.map_or((None, None), |l| (l.five, l.five_reset));
        let mut why = None;
        if let Some(five) = five {
            let passed = cfg
                .handoff
                .steps
                .iter()
                .copied()
                .filter(|s| f64::from(*s) <= five)
                .max()
                .unwrap_or(0);
            // Harnesses round the end of the window differently.
            let same = |a: Option<i64>| match (a, reset) {
                (Some(a), Some(b)) => (a - b).abs() < 600,
                (a, b) => a == b,
            };
            match self.done {
                Some((done, window)) if same(window) => {
                    if passed > done {
                        why = Some(Why::Step(passed));
                    }
                }
                Some(_) => {
                    self.done = Some((0, reset));
                    why = (passed > 0).then_some(Why::Step(passed));
                }
                None => self.done = Some((passed, reset)),
            }
        }
        let full = r
            .context
            .is_some_and(|c| c >= f64::from(cfg.handoff.context_step));
        self.full &= full;
        self.strained &= strained;
        why.or((full && !self.full).then_some(Why::Context))
            .or((strained && !self.strained).then_some(Why::Pressure))
    }
    fn finish(&mut self, why: Why) {
        match why {
            Why::Step(n) => {
                if let Some((done, _)) = &mut self.done {
                    *done = n;
                }
            }
            Why::Context => self.full = true,
            Why::Pressure => self.strained = true,
            Why::Asked => {}
        }
    }
}

/// What the watcher needs to know about an agent.
pub struct Watched {
    pub cfg: Config,
    pub harness: Harness,
    pub workdir: PathBuf,
    /// When it started, in seconds since 1970.
    pub since: i64,
    pub meter: Arc<Meter>,
}
struct Look {
    reading: Reading,
    session: Option<Session>,
}
/// Reads the store and the end of the log.
fn look(w: &Watched) -> Result<Look> {
    let db = Store::open(&w.cfg.home)?;
    let kind = w.harness.kind;
    let mut session = match kind {
        Some(kind) => hub_handoff::session_in(&db, &w.cfg, kind, &w.workdir, w.since)?,
        None => None,
    };
    if let Some(s) = &session {
        hub_handoff::refresh(&db, s)?;
        session = db.session(&s.id)?;
    }
    let limits = match kind {
        Some(kind) => db.limits(kind.name())?,
        None => None,
    };
    Ok(Look {
        reading: Reading {
            limited: limits.is_some_and(|l| checkpoint::limited(&l)),
            limits,
            context: session.as_ref().and_then(|s| s.context),
            session: session.as_ref().map(|s| s.id.clone()),
        },
        session,
    })
}
/// Watches an agent until the task is aborted, and has its session summarized in time if
/// the user wants that.
pub fn watch(w: Watched, tell: impl Fn(Sensed) + Send + Sync + 'static) -> JoinHandle<()> {
    let w = Arc::new(w);
    tokio::spawn(async move {
        let mut steps = Steps::default();
        let mut last = Reading::default();
        // A limit that was reached before the agent started is not its own.
        let mut stopped = w.since * 1000;
        let agy = w.harness.name == hub_schema::auth::ANTIGRAVITY;
        let mut asked: Option<Instant> = None;
        let mut news = news().subscribe();
        loop {
            // The first look waits too, because the start of an agent needs the disk.
            tokio::select! {
                () = tokio::time::sleep(PERIOD) => {}
                _ = news.changed() => {}
            }
            if agy && asked.is_none_or(|t| t.elapsed() >= ANTIGRAVITY) {
                asked = Some(Instant::now());
                if let Some(limits) = antigravity().await {
                    let home = w.cfg.home.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        Store::open(&home)?.limits_seen("gemini", &limits)
                    })
                    .await;
                }
            }
            let one = w.clone();
            let Ok(Ok(found)) = tokio::task::spawn_blocking(move || look(&one)).await else {
                continue;
            };
            let limited = found.session.as_ref().and_then(|s| s.limited);
            if found.reading != last {
                last = found.reading.clone();
                tell(Sensed::Reading(last.clone()));
            }
            if let Some(at) = limited.filter(|t| *t > stopped) {
                stopped = at;
                let saved = shadow(&w, found.session, at).await;
                tell(Sensed::Stopped(saved));
                continue;
            }
            if !w.cfg.handoff.checkpoints || last.limited {
                continue;
            }
            let strained = w.meter.pressure() != PressureLevel::Normal;
            let (Some(why), Some(id)) = (steps.due(&w.cfg, &last, strained), &last.session) else {
                continue;
            };
            // A failure is not repeated before the next step. The handoff works without.
            match checkpoint::run(&w.cfg, id, why).await {
                Ok(Done::Saved(s)) => {
                    steps.finish(why);
                    tell(Sensed::Summary(s.model));
                }
                // Asked again when there is more to summarize, or somebody is done.
                Ok(Done::Unchanged | Done::Busy | Done::Limited) => {}
                Err(e) => {
                    steps.finish(why);
                    tracing::debug!("no summary: {e:#}");
                }
            }
        }
    })
}
/// Saves the handoff of an agent that stopped at a limit.
pub async fn shadow(w: &Watched, session: Option<Session>, at: i64) -> Option<PathBuf> {
    let (cfg, root) = (w.cfg.clone(), w.workdir.clone());
    let save = move || {
        let db = Store::open(&cfg.home)?;
        hub_handoff::shadow(&db, &cfg, session, &root, at)
    };
    let saved = tokio::task::spawn_blocking(save).await.ok()?.ok()?;
    saved.map(|s| s.path)
}

/// Reads what Claude Code tells its status line. Only subscriptions have limits there.
pub fn status(cfg: &Config, input: &Value) -> Result<()> {
    let window = |name: &str| {
        let w = &input["rate_limits"][name];
        (w["used_percentage"].as_f64(), w["resets_at"].as_i64())
    };
    let ((five, five_reset), (week, week_reset)) = (window("five_hour"), window("seven_day"));
    let context = input["context_window"]["used_percentage"].as_f64();
    // It comes several times a second while Claude works.
    if *news().borrow() == [five, week, context] {
        return Ok(());
    }
    let ts = millis();
    let db = Store::open(&cfg.home)?;
    if five.is_some() || week.is_some() {
        let limits = Limits {
            five,
            five_reset,
            week,
            week_reset,
            ts,
            limited: None,
        };
        db.limits_seen(HarnessKind::ClaudeCode.name(), &limits)?;
    }
    if let Some(id) = input["session_id"].as_str() {
        db.context_seen(&hub_redact::identity(id), context)?;
    }
    news().send_replace([five, week, context]);
    Ok(())
}
/// The status line for users who have none of their own.
pub fn line(input: &Value) -> String {
    let mut parts = vec![];
    for (name, path) in [
        ("5h", "/rate_limits/five_hour/used_percentage"),
        ("week", "/rate_limits/seven_day/used_percentage"),
        ("context", "/context_window/used_percentage"),
    ] {
        if let Some(used) = input.pointer(path).and_then(Value::as_f64) {
            parts.push(format!("{name} {used:.0}%"));
        }
    }
    parts.join("  ")
}
/// The command of the user's own status line, from the settings that Claude Code reads.
pub(crate) fn own_status_line(home: &Path, project: &Path) -> Option<String> {
    let files = [
        project.join(".claude/settings.local.json"),
        project.join(".claude/settings.json"),
        std::env::var_os("CLAUDE_CONFIG_DIR")
            .map_or_else(|| home.join(".claude"), PathBuf::from)
            .join("settings.json"),
    ];
    files.iter().find_map(|path| {
        let v: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        v["statusLine"]["command"].as_str().map(Into::into)
    })
}

/// Asks Antigravity how much is used. This costs no tokens.
async fn antigravity() -> Option<Limits> {
    let out = tokio::process::Command::new("agy")
        .args(["usage", "--json"])
        .current_dir("/")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(20), out)
        .await
        .ok()?
        .ok()?;
    antigravity_limits(&serde_json::from_slice(&out.stdout).ok()?)
}
fn antigravity_limits(v: &Value) -> Option<Limits> {
    // The first group has the models of Gemini.
    let buckets = v.pointer("/command/data/groups/0/buckets")?.as_array()?;
    let find = |window: &str| {
        let b = buckets.iter().find(|b| b["window"] == window)?;
        let used = 100.0 - b["remaining_fraction"].as_f64()? * 100.0;
        let reset = b["reset_time"]
            .as_str()
            .and_then(hub_adapters::events::seconds);
        Some((used.clamp(0.0, 100.0), reset))
    };
    let (five, week) = (find("5h"), find("weekly"));
    five.or(week)?;
    Some(Limits {
        five: five.map(|f| f.0),
        five_reset: five.and_then(|f| f.1),
        week: week.map(|w| w.0),
        week_reset: week.and_then(|w| w.1),
        ts: millis(),
        limited: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn reading(five: f64, reset: i64, context: f64) -> Reading {
        Reading {
            limits: Some(Limits {
                five: Some(five),
                five_reset: Some(reset),
                ..Default::default()
            }),
            context: Some(context),
            ..Default::default()
        }
    }
    #[test]
    fn every_step_is_due_once() {
        let cfg = Config::default();
        let mut s = Steps::default();
        let mut due = |five, reset, context, strained| {
            let why = s.due(&cfg, &reading(five, reset, context), strained);
            if let Some(why) = why {
                s.finish(why);
            }
            why
        };
        // What was used before is not the work of this session.
        assert_eq!(due(25.0, 1000, 10.0, false), None);
        assert_eq!(due(39.9, 1000, 10.0, false), None);
        for step in [40, 60, 80, 90] {
            assert_eq!(
                due(f64::from(step), 1001, 10.0, false),
                Some(Why::Step(step))
            );
            assert_eq!(due(f64::from(step) + 1.0, 1000, 10.0, false), None);
        }
        // A new window begins at the first step.
        assert_eq!(due(5.0, 9000, 10.0, false), None);
        assert_eq!(due(21.0, 9000, 10.0, false), Some(Why::Step(20)));
        // The context is compacted and fills up again.
        assert_eq!(due(22.0, 9000, 81.0, false), Some(Why::Context));
        assert_eq!(due(22.0, 9000, 85.0, false), None);
        assert_eq!(due(22.0, 9000, 30.0, true), Some(Why::Pressure));
        assert_eq!(due(22.0, 9000, 80.0, true), Some(Why::Context));
    }
    #[test]
    fn a_step_waits_for_enough_work() {
        let (cfg, mut s) = (Config::default(), Steps::default());
        assert_eq!(s.due(&cfg, &reading(5.0, 1, 0.0), false), None);
        for five in [41.0, 45.0] {
            assert_eq!(
                s.due(&cfg, &reading(five, 1, 0.0), false),
                Some(Why::Step(40))
            );
        }
        assert_eq!(
            s.due(&cfg, &reading(61.0, 1, 0.0), false),
            Some(Why::Step(60))
        );
    }
    #[test]
    fn what_the_harnesses_report() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = Config::open(dir.path().join("state"))?;
        let db = Store::open(&cfg.home)?;
        let seen = hub_store::Seen {
            first: 1,
            last: 1,
            ..Default::default()
        };
        db.seen("s1", "claude", &seen, None)?;
        let reset = hub_schema::now() + 3600;
        let v = json!({"session_id":"s1","context_window":{"used_percentage":43.5},
            "rate_limits":{"five_hour":{"used_percentage":81.2,"resets_at":reset},"seven_day":{"used_percentage":12,"resets_at":reset}}});
        status(&cfg, &v)?;
        let l = db.limits("claude")?.unwrap();
        assert_eq!(
            (l.five, l.week, l.five_reset),
            (Some(81.2), Some(12.0), Some(reset))
        );
        assert_eq!(db.session("s1")?.unwrap().context, Some(43.5));
        assert_eq!(line(&v), "5h 81%  week 12%  context 44%");
        // Before the first answer, and with an API key, there are no limits.
        status(
            &cfg,
            &json!({"session_id":"s1","context_window":{"used_percentage":null}}),
        )?;
        assert_eq!(db.limits("claude")?.unwrap().five, Some(81.2));
        assert_eq!(line(&json!({})), "");
        let v = json!({"command":{"data":{"groups":[{"name":"Gemini Models","buckets":[
            {"window":"weekly","remaining_fraction":0.5,"reset_time":"2027-01-02T12:58:34Z"},
            {"window":"5h","remaining_fraction":0.08,"reset_time":"2026-12-30T00:18:49Z"}]}]}}});
        let l = antigravity_limits(&v).unwrap();
        assert_eq!((l.five.unwrap().round(), l.week), (92.0, Some(50.0)));
        assert_eq!(l.five_reset, Some(1_798_589_929));
        assert!(antigravity_limits(&json!({"error":"offline"})).is_none());
        Ok(())
    }
    #[test]
    fn the_status_line_of_the_user_stays() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (home, project) = (dir.path().join("home"), dir.path().join("project"));
        for folder in [&home, &project] {
            std::fs::create_dir_all(folder.join(".claude"))?;
        }
        assert_eq!(own_status_line(&home, &project), None);
        let write = |path: PathBuf, command: &str| {
            std::fs::write(
                path,
                json!({"statusLine":{"type":"command","command":command}}).to_string(),
            )
        };
        write(home.join(".claude/settings.json"), "mine")?;
        assert_eq!(own_status_line(&home, &project).as_deref(), Some("mine"));
        write(project.join(".claude/settings.local.json"), "local")?;
        assert_eq!(own_status_line(&home, &project).as_deref(), Some("local"));
        Ok(())
    }
}
