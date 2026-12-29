//! Summaries of sessions by the small model of the same provider, through the official
//! command line that the user is logged in to. A handoff never waits for one: it takes the
//! last summary and compiles everything after it.
use crate::{Job, prepare, vendor, vendor::Purpose};
use anyhow::{Context, Result, ensure};
use hub_handoff::digest::{Digest, HEADING, digest};
use hub_schema::{Config, Harness};
use hub_store::{Limits, Session, Store, Summary, millis};
use std::{fs::File, os::unix::fs::OpenOptionsExt, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{Instant, timeout},
};

/// Tells the hooks of the hub that this session is only a summary.
pub const VARIABLE: &str = "AGENTHUB_CHECKPOINT";

/// Why a summary is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// This percentage of the five-hour limit is used up.
    Step(u8),
    /// The context window is nearly full.
    Context,
    /// The memory of the Mac is under pressure, so the agent may have to end.
    Pressure,
    /// The user wants one now.
    Asked,
}
#[derive(Debug, Clone, PartialEq)]
pub enum Done {
    Saved(Summary),
    /// Not enough happened since the last one.
    Unchanged,
    /// Another summary is being written.
    Busy,
    /// The account has reached its limit, so no model is asked.
    Limited,
}
/// Whether the account of a harness has reached a limit that has not started again.
pub fn limited(l: &Limits) -> bool {
    let now = millis();
    let full = |used: Option<f64>, reset: Option<i64>| {
        used.is_some_and(|u| u >= 100.0) && reset.is_none_or(|t| t * 1000 > now)
    };
    if full(l.five, l.five_reset) || full(l.week, l.week_reset) {
        return true;
    }
    // Known from an error. The window that it was about has ended when a new one is open.
    l.limited.filter(|t| *t > 0).is_some_and(|t| {
        let over = l
            .five_reset
            .is_some_and(|reset| reset * 1000 - 5 * 3_600_000 > t);
        !over && now - t < 5 * 3_600_000 && !(l.ts > t && l.five.is_some_and(|u| u < 100.0))
    })
}
/// Whether enough happened since the last summary: new turns, or changed files.
fn enough(db: &Store, cfg: &Config, s: &Session, since: i64) -> Result<(bool, bool)> {
    let (prompts, replies) = db.signal_count(&s.id, since)?;
    let files: i64 = db.db.query_row(
        "SELECT count(DISTINCT path) FROM edges WHERE session=? AND ts>?",
        hub_store::rusqlite::params![s.id, since],
        |r| r.get(0),
    )?;
    let turns = prompts + replies;
    let enough =
        turns >= i64::from(cfg.handoff.min_turns) || files >= i64::from(cfg.handoff.min_files);
    Ok((turns + files > 0, enough))
}
struct Plan {
    /// Only one summary is written at a time on this machine.
    _alone: File,
    digest: Digest,
    session: Session,
}
fn plan(cfg: &Config, session: &str, why: Why) -> Result<std::result::Result<Plan, Done>> {
    let db = Store::open(&cfg.home)?;
    let s = db.session(session)?.context("the session is not known")?;
    if db.limits(&s.origin)?.is_some_and(|l| limited(&l)) {
        return Ok(Err(Done::Limited));
    }
    let dir = cfg.home.join("handoffs");
    hub_schema::private_dir(&dir)?;
    let alone = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(".checkpoint.lock"))?;
    if alone.try_lock().is_err() {
        return Ok(Err(Done::Busy));
    }
    hub_handoff::refresh(&db, &s)?;
    let since = db.summary(session)?.map_or(i64::MIN, |s| s.upto);
    let (some, enough) = enough(&db, cfg, &s, since)?;
    if !(enough || some && why == Why::Asked) {
        return Ok(Err(Done::Unchanged));
    }
    let digest = digest(&db, cfg, &s)?;
    ensure!(!digest.text.is_empty(), "the session has no log yet");
    Ok(Ok(Plan {
        _alone: alone,
        digest,
        session: s,
    }))
}
/// The answer from its first heading on. Without it, the model refused, asked something
/// back or never got the log, and the next agent must not read that as a fact.
fn summary(answer: &str) -> Option<&str> {
    let start = answer
        .match_indices(HEADING)
        .map(|(at, _)| at)
        .find(|at| *at == 0 || answer.as_bytes()[at - 1] == b'\n')?;
    Some(answer[start..].trim())
}
/// The harness of a session, or the one that the user chose for its summaries.
fn job(
    cfg: &Config,
    origin: &str,
    dir: &std::path::Path,
    text: String,
) -> Result<(Job, String, String)> {
    let own = cfg.handoff.summarizer.get(origin);
    let mut c = cfg.clone();
    c.quiet = true;
    // It needs nothing of what the session may do.
    (c.add_dirs, c.harness_write) = (vec![], vec![]);
    (c.clone_workspace, c.sandbox, c.traceparent) = (false, None, None);
    // One more than the agents of the user.
    c.max_agents += 1;
    c.harness_mb = own
        .and_then(|o| o.memory_mb)
        .unwrap_or(cfg.handoff.memory_mb);
    if let Some(profile) = own.and_then(|o| o.profile.clone()) {
        c.choice.mode = Some(hub_schema::AuthMode::Api);
        c.choice.profile = Some(profile);
    }
    c.choice.max_budget_usd = None;
    let (h, args, model) = match own.and_then(|o| o.command.clone()) {
        Some(command) => {
            ensure!(!command.is_empty(), "the summarizer has an empty command");
            let name = "summarizer".to_owned();
            c.harnesses.insert(
                name.clone(),
                hub_schema::auth::CustomHarness {
                    command: command.clone(),
                    ..Default::default()
                },
            );
            let h = Harness { name, kind: None };
            let model = own.and_then(|o| o.model.clone());
            let model = model.unwrap_or_else(|| command[0].clone());
            (h, command, model)
        }
        None => {
            let mut h = Harness::resolve(&c, origin)?;
            if origin == "gemini" && c.harness == hub_schema::auth::ANTIGRAVITY {
                h.name = c.harness.clone();
            }
            let model = own.and_then(|o| o.model.as_deref());
            let args = vendor::checkpoint(&c, &h, model)?;
            let small = vendor::small_model(&h, &args).unwrap_or_default();
            let model = model.unwrap_or(small).to_owned();
            (h, args, model)
        }
    };
    let text = vendor::message(&h, &args, text);
    let (mut job, _) = prepare(&c, &h, args, Purpose::Checkpoint, None, 0, Some(dir))?;
    job.command.env(VARIABLE, "1");
    Ok((job, model, text))
}
/// Lets the small model summarize a session, unless too little happened or nothing may be
/// spent. An error means that there is no new summary and never that something is lost.
pub async fn run(cfg: &Config, session: &str, why: Why) -> Result<Done> {
    let (c, id) = (cfg.clone(), session.to_owned());
    let plan = match tokio::task::spawn_blocking(move || plan(&c, &id, why)).await?? {
        Ok(plan) => plan,
        Err(done) => return Ok(done),
    };
    let start = Instant::now();
    let limit = Duration::from_secs(cfg.handoff.timeout_secs);
    // Ingestion knows by the name that the sessions in it are no work of the user.
    let dir = tempfile::Builder::new()
        .prefix(hub_handoff::CHECKPOINTS)
        .tempdir_in("/private/tmp")
        .or_else(|_| {
            tempfile::Builder::new()
                .prefix(hub_handoff::CHECKPOINTS)
                .tempdir()
        })?;
    let (job, model, text) = job(cfg, &plan.session.origin, dir.path(), plan.digest.text)?;
    let mut lease = job.piped(cfg)?;
    let mut input = lease.stdin.take().context("no input")?;
    let mut output = lease.stdout.take().context("no output")?.take(4 << 20);
    let talk = async {
        let write = async {
            // A program that does not read everything can still answer.
            let _ = input.write_all(text.as_bytes()).await;
            drop(input);
        };
        let mut bytes = vec![];
        let (_, read) = tokio::join!(write, output.read_to_end(&mut bytes));
        read?;
        anyhow::Ok((bytes, lease.wait().await?))
    };
    let talked = timeout(limit, talk).await;
    let (bytes, ended) = match talked {
        Ok(done) => done?,
        Err(_) => {
            lease.stop().await?;
            anyhow::bail!("{model} did not answer within {} s", limit.as_secs());
        }
    };
    let raw = String::from_utf8_lossy(&bytes);
    let known = cfg
        .handoff
        .summarizer
        .get(&plan.session.origin)
        .is_none_or(|o| o.command.is_none());
    let answer = if known {
        vendor::answer(&raw)
    } else {
        Ok(raw.into_owned())
    };
    let (c, id, origin) = (cfg.clone(), plan.session.id, plan.session.origin);
    let (upto, tokens) = (plan.digest.upto, plan.digest.tokens as i64);
    let ms = start.elapsed().as_millis() as i64;
    tokio::task::spawn_blocking(move || {
        let db = Store::open(&c.home)?;
        let body = match (answer, ended.success()) {
            (Ok(body), Ok(())) => hub_redact::clean(summary(&body).unwrap_or_default()),
            (answer, ended) => {
                let error = match (answer, ended) {
                    (Err(e), _) | (_, Err(e)) => e,
                    _ => unreachable!(),
                };
                if hub_adapters::signals::is_limit(&format!("{error:#}")) {
                    // The next steps do not try it again.
                    let now = millis();
                    let limits = Limits {
                        ts: now,
                        limited: Some(now),
                        ..Default::default()
                    };
                    db.limits_seen(&origin, &limits)?;
                }
                return Err(error.context(format!("{model} wrote no summary")));
            }
        };
        ensure!(
            body.len() > 80,
            "{model} did not answer in the format of a summary"
        );
        let summary = Summary {
            session: id,
            ts: millis(),
            upto,
            step: match why {
                Why::Step(n) => Some(n.into()),
                _ => None,
            },
            model,
            body: hub_adapters::signals::keep(&body, 5000, 1000),
            diff: None,
            tokens,
            ms,
        };
        db.summarize(&summary)?;
        Ok(Done::Saved(summary))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_summary_is_kept() {
        for (answer, kept) in [
            ("## State\nDone.\n", Some("## State\nDone.")),
            ("Here it is:\n\n## State\nDone.", Some("## State\nDone.")),
            ("I did not receive any text. Write ## State first.", None),
            ("", None),
        ] {
            assert_eq!(summary(answer), kept);
        }
    }
    #[test]
    fn a_limit_ends_with_its_window() {
        let now = millis();
        let hour = 3_600_000;
        let l = |five, reset: Option<i64>, limited: Option<i64>, ts| {
            limited_at(Limits {
                five,
                five_reset: reset.map(|r| (now + r) / 1000),
                limited: limited.map(|t| now + t),
                ts: now + ts,
                ..Default::default()
            })
        };
        fn limited_at(l: Limits) -> bool {
            limited(&l)
        }
        assert!(!l(None, None, None, 0) && !l(Some(99.0), Some(hour), None, 0));
        assert!(l(Some(100.0), Some(hour), None, 0) && !l(Some(100.0), Some(-hour), None, 0));
        // An error in the log, before and after the window has ended.
        assert!(l(Some(97.0), Some(hour), Some(-1000), -5000));
        assert!(l(None, None, Some(-hour), -hour) && !l(None, None, Some(-6 * hour), 0));
        assert!(!l(None, Some(5 * hour - 1000), Some(-hour), -hour));
        // The harness reports again that something is left.
        assert!(!l(Some(3.0), Some(hour), Some(-5000), 0));
    }
}
