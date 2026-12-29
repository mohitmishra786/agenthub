//! `ah handoff` compiles a packet and hands it out. Nobody has to say first who reads it.
use crate::launch;
use anyhow::Result;
use clap::Args;
use hub_handoff::{Choice, Packet, Request};
use hub_schema::Config;
use hub_store::Store;
use std::{io::IsTerminal, process::ExitCode, time::Instant};

pub const ABOUT: &str = "Compile what the next agent needs to know, without a model.\n\n\
The packet has the goal, the changed files, what did not work, the state of Git, the checks to\n\
run and where the evidence is. It also works for a session that is closed or has reached its\n\
limit. Without an option for the output, it is saved to a file and the path is printed.\n\n\
    ah handoff --copy                 the latest session of this project, to the clipboard\n\
    ah handoff --last codex --stdout  the latest one of Codex, as Markdown\n\
    ah handoff --to claude            start Claude with it";

#[derive(Debug, PartialEq, Eq, Args)]
pub struct Handoff {
    /// What to do next. Without it, the requests in the session say so.
    goal: Option<String>,
    /// The session, by its ID or the start of it.
    #[arg(long, value_name = "ID", conflicts_with = "last")]
    session: Option<String>,
    /// The latest session of a harness, also of a closed one.
    #[arg(long, value_name = "HARNESS")]
    last: Option<String>,
    /// Put the packet on the clipboard.
    #[arg(long)]
    copy: bool,
    /// Save it to a new file, and print the path.
    #[arg(long)]
    file: bool,
    /// Print it.
    #[arg(long)]
    stdout: bool,
    /// Start an agent that continues from it.
    #[arg(long, value_name = "HARNESS", conflicts_with = "stdout")]
    to: Option<String>,
    /// Have the small model of the same harness summarize the session first. Without an
    /// answer, for example at a limit, the packet is complete all the same.
    #[arg(long)]
    summarize: bool,
    /// Show the latest sessions, and compile nothing.
    #[arg(long)]
    list: bool,
}
fn list(db: &Store) -> Result<()> {
    db.signals_missing()?;
    for s in db.latest_sessions(None, None, 20)? {
        let goal = db.first_prompt(&s.id)?.and_then(|p| p.body);
        let goal: String = goal
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(70)
            .collect();
        let id: String = s.id.chars().take(18).collect();
        println!(
            "{}  {:<8}  {id:<18}  {goal}",
            hub_handoff::clock(s.updated),
            s.origin
        );
    }
    Ok(())
}
/// Only says what happened. The handoff is made in any case.
fn summarize(cfg: &Config, session: &str) -> Result<()> {
    use hub_acp::checkpoint::{self, Done, Why};
    launch::outermost()?;
    let done = crate::runtime()?.block_on(checkpoint::run(cfg, session, Why::Asked));
    let text = match done {
        Ok(Done::Saved(s)) => format!(
            "{} read about {} tokens and wrote a summary in {:.1} s.",
            s.model,
            s.tokens,
            s.ms as f64 / 1000.0
        ),
        Ok(Done::Unchanged) => "The last summary is still up to date.".into(),
        Ok(Done::Busy) => "Another summary is being written, so this one is without it.".into(),
        Ok(Done::Limited) => {
            "The account has reached its limit, so no model was asked. The handoff is complete without it.".into()
        }
        Err(e) => format!("No summary: {e:#}. The handoff is complete without it."),
    };
    eprintln!("{text}");
    Ok(())
}
pub fn run(plan: Handoff) -> Result<ExitCode> {
    let start = Instant::now();
    let cfg = Config::load()?;
    let db = Store::open(&cfg.home)?;
    if plan.list {
        list(&db)?;
        return Ok(ExitCode::SUCCESS);
    }
    let root = std::env::current_dir()?;
    let choice = Choice {
        session: plan.session.as_deref(),
        last: plan.last.as_deref(),
    };
    let session = match hub_handoff::find(&db, &root, choice) {
        // A name that only labels the capsule, as in earlier versions.
        Err(_) if plan.goal.is_some() && plan.session.is_some() => None,
        found => found?,
    };
    anyhow::ensure!(
        session.is_some() || plan.goal.is_some(),
        "there is no session of this project in the store yet. `ah handoff --list` shows the latest ones"
    );
    if let Some(s) = session.as_ref().filter(|_| plan.summarize) {
        summarize(&cfg, &s.id)?;
    }
    let mut request = Request {
        session,
        goal: plan.goal.as_deref(),
        root,
        only_root: false,
    };
    let (packet, slow) = hub_handoff::current(&db, &cfg, &mut request)?;
    if slow {
        eprintln!(
            "This session was not indexed yet, so this took {:.1} s. The next time is faster.",
            start.elapsed().as_secs_f64()
        );
    }
    let out = plan.copy || plan.file || plan.stdout || plan.to.is_some();
    if !out && plan.goal.is_some() {
        println!("{}", hub_handoff::save_capsule(&db, &packet, false)?);
        return Ok(ExitCode::SUCCESS);
    }
    deliver(&cfg, &db, &plan, &packet, out)
}
fn deliver(
    cfg: &Config,
    db: &Store,
    plan: &Handoff,
    packet: &Packet,
    out: bool,
) -> Result<ExitCode> {
    let mut diff = None;
    // The reader of the clipboard needs the whole diff as well.
    if plan.file || !out || (plan.copy || plan.stdout) && packet.diff.is_some() {
        let saved = hub_handoff::save_file(cfg, packet)?;
        if plan.file || !out {
            if plan.stdout {
                eprintln!("{}", saved.path.display());
            } else {
                println!("{}", saved.path.display());
            }
        }
        diff = saved.diff;
    }
    let text = || {
        packet
            .text
            .replace(hub_handoff::PLACE, &hub_handoff::whole(diff.as_deref()))
    };
    if plan.copy {
        hub_handoff::copy(&text())?;
        eprintln!(
            "The handoff is on the clipboard, about {} tokens.",
            hub_handoff::tokens(&packet.text)
        );
    }
    if plan.stdout {
        print!("{}", text());
    }
    if let Some(name) = &plan.to {
        launch::outermost()?;
        let id = hub_handoff::save_capsule(db, packet, false)?;
        let agent = launch::Agent {
            name: name.clone(),
            args: vec![],
        };
        return crate::runtime()?.block_on(launch::run(cfg, agent, Some(&id), false));
    }
    if !out && std::io::stdout().is_terminal() {
        eprintln!("Use --copy, --stdout or --to HARNESS to pass it on at once.");
    }
    Ok(ExitCode::SUCCESS)
}
