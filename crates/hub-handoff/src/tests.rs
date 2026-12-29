use super::*;
use hub_schema::now;
use hub_store::{Kind, Seen, Signal, hash, millis};
use std::{fs, process::Command};

const SECRET: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

struct Fixture {
    _dir: tempfile::TempDir,
    cfg: Config,
    db: Store,
    root: std::path::PathBuf,
    ts: i64,
    n: i64,
}
fn git(root: &Path, args: &[&str]) {
    let done = Command::new("git")
        .args(["-c", "user.name=n", "-c", "user.email=e@example.org"])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(done.status.success(), "{args:?}");
}
impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?.join("parser");
        fs::create_dir_all(root.join("src"))?;
        fs::write(root.join("src/lib.rs"), "fn one() {}\n")?;
        fs::write(root.join("Cargo.toml"), "[package]\n")?;
        git(&root, &["init", "-q", "-b", "topic"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "first"]);
        let mut cfg = Config::open(dir.path().join("state"))?;
        // This is about the content. Other tests may slow Git down.
        cfg.handoff.git_ms = 10_000;
        Ok(Self {
            db: Store::open(&cfg.home)?,
            cfg,
            _dir: dir,
            root,
            ts: millis() - 1_000_000,
            n: 0,
        })
    }
    fn add(&mut self, s: Signal) -> Result<()> {
        self.n += 1;
        self.ts += 1000;
        self.db.signal(
            "session-one",
            &self.n.to_string(),
            &Signal { ts: self.ts, ..s },
        )?;
        let seen = Seen {
            cwd: Some(self.root.to_str().unwrap().into()),
            first: self.ts,
            last: self.ts,
            ..Default::default()
        };
        self.db.seen("session-one", "claude", &seen, None)?;
        self.db
            .session_project("session-one", "claude", &hub_trace::repo(&self.root))
    }
    fn say(&mut self, kind: Kind, text: &str) -> Result<()> {
        self.add(Signal {
            body: Some(hub_adapters::signals::keep(text, 3000, 1000)),
            ..Signal::new(0, kind)
        })
    }
    fn run(&mut self, command: &str, why: Option<&str>) -> Result<()> {
        self.add(Signal {
            tool: Some("Bash".into()),
            body: Some(command.into()),
            ok: Some(why.is_none()),
            code: why.map(|_| 101),
            detail: why.map(hub_adapters::signals::reason),
            blob: why.map(|w| hash(w.as_bytes())),
            ..Signal::new(0, Kind::Call)
        })
    }
    fn edit(&self, path: &str) -> Result<()> {
        hub_trace::record(
            &self.db,
            &hub_schema::AgentTraceEdge {
                repo_id: hub_trace::repo(&self.root),
                file_path: path.into(),
                line_start: 1,
                line_end: 2,
                vcs_rev: String::new(),
                session_id: "session-one".into(),
            },
            Some("claude"),
            Some(self.ts),
        )
    }
    fn packet(&self) -> Result<Packet> {
        let session = find(&self.db, &self.root, Choice::default())?;
        let mut r = Request {
            session,
            root: self.root.clone(),
            ..Default::default()
        };
        Ok(current(&self.db, &self.cfg, &mut r)?.0)
    }
}
#[test]
fn a_packet_has_what_the_next_agent_needs() -> Result<()> {
    let mut f = Fixture::new()?;
    f.say(Kind::Prompt, "Write a parser for the config format")?;
    f.run(
        "cargo test nested",
        Some("error: nested tables are not supported"),
    )?;
    f.run("cargo clippy", Some("error: unused variable"))?;
    f.run("cargo clippy", None)?;
    f.run("git checkout -- src/old.rs", None)?;
    f.say(
        Kind::Prompt,
        &format!("Now support nested tables, token={SECRET}"),
    )?;
    f.say(
        Kind::Reply,
        &"The lexer keeps a stack of open tables. ".repeat(8),
    )?;
    fs::write(
        f.root.join("src/lib.rs"),
        format!("fn two() {{}}\n// password={SECRET}\n"),
    )?;
    fs::write(f.root.join("src/new.rs"), "")?;
    f.edit("src/lib.rs")?;
    let p = f.packet()?;
    let t = &p.text;
    for part in [
        "# Handoff: parser",
        "First request: Write a parser",
        "**Latest request**, turn 2: Now support nested",
        "stack of open tables",
        "`src/lib.rs` (not committed, M, turn 2)",
        "1. `cargo test nested` failed in turn 1, exit code 101",
        "nested tables are not supported",
        "Failed first and worked later: `cargo clippy`",
        "Thrown away with: `git checkout -- src/old.rs`",
        "branch `topic`",
        "Latest commit: ",
        "`src/new.rs` ??",
        "+fn two() {}",
        "- [ ] `cargo clippy` (last passed in turn 1)",
        "- [ ] `cargo test nested` (last failed in turn 1)",
        "Session `session-one` of claude, 2 turns",
        "`read_blob`",
    ] {
        assert!(t.contains(part), "{part}\n{t}");
    }
    assert!(!t.contains("ghp_") && !t.contains(PLACE), "{t}");
    assert_eq!(p.dead_ends.len(), 1);
    // The parts that change least come first.
    let at = |s: &str| t.find(s).unwrap();
    assert!(at("## Goal") < at("## Files") && at("## Files") < at("## Repository"));
    Ok(())
}
#[test]
fn large_sessions_and_diffs_stay_small() -> Result<()> {
    let mut f = Fixture::new()?;
    for n in 0..60 {
        f.say(
            Kind::Prompt,
            &format!("Request number {n}: {}", "many words here ".repeat(200)),
        )?;
        f.run(
            &format!("make part{n}"),
            Some(&format!(
                "error in part {n}\n{}",
                "long line of output ".repeat(80)
            )),
        )?;
        f.say(Kind::Reply, &"a conclusion with details ".repeat(100))?;
        fs::write(f.root.join(format!("src/f{n}.rs")), "x\n")?;
    }
    git(&f.root, &["add", "."]);
    let body: String = (0..9000).map(|n| format!("let v{n} = {n};\n")).collect();
    fs::write(
        f.root.join("src/lib.rs"),
        format!("{body}// key ghp_{}\n", &SECRET[4..]),
    )?;
    for n in 0..60 {
        f.edit(&format!("src/f{n}.rs"))?;
    }
    let p = f.packet()?;
    let n = tokens(&p.text);
    assert!((900..=f.cfg.handoff.tokens).contains(&n), "{n}");
    assert!(p.text.contains("Request number 59") && p.text.contains("make part59"));
    let diff = p.diff.as_ref().unwrap();
    assert!(diff.contains("let v8999") && !diff.contains("ghp_"));
    let saved = save_file(&f.cfg, &p)?;
    let text = deliver::read(&saved.path);
    assert!(text.contains(saved.diff.unwrap().to_str().unwrap()) && !text.contains(PLACE));
    // As a capsule, any agent can read it.
    let id = save_capsule(&f.db, &p, false)?;
    let c = hub_capsule::read(&f.db, &id)?;
    assert!(c.packet.unwrap().contains("capsule_read") && c.vcs_diff.contains("v8999"));
    Ok(())
}
#[test]
fn parallel_handoffs_never_share_a_file() -> Result<()> {
    let mut f = Fixture::new()?;
    f.say(Kind::Prompt, "Do the first | thing")?;
    let p = f.packet()?;
    let start = std::sync::Barrier::new(8);
    let mut paths: Vec<_> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    save_file(&f.cfg, &p).unwrap().path
                })
            })
            .collect();
        all.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let index = paths[0].with_file_name("INDEX.md");
    paths.sort();
    paths.dedup();
    assert_eq!(paths.len(), 8);
    let text = deliver::read(&index);
    assert_eq!(text.matches("# Handoffs of").count(), 1);
    for path in &paths {
        let name = path.file_name().unwrap().to_str().unwrap();
        assert_eq!(text.matches(&format!("({name})")).count(), 1);
        assert_eq!(deliver::read(path), p.text);
        assert_eq!(deliver::mode(path), 0o600);
    }
    assert!(text.contains("Do the first / thing"));
    assert_eq!(deliver::mode(index.parent().unwrap()), 0o700);
    assert!(!index.with_file_name("CHRONICLE.md").exists());
    let mut cfg = f.cfg.clone();
    cfg.handoff.chronicle = vec![f.root.to_str().unwrap().into()];
    save_file(&cfg, &p)?;
    assert!(deliver::read(&index.with_file_name("CHRONICLE.md")).contains("Do the first"));
    Ok(())
}
#[test]
fn sessions_are_found_by_name_harness_and_project() -> Result<()> {
    let mut f = Fixture::new()?;
    f.say(Kind::Prompt, "Do the first thing")?;
    let other = f.root.parent().unwrap();
    let of = |choice| find(&f.db, &f.root, choice);
    let last = |h| Choice {
        last: Some(h),
        ..Default::default()
    };
    let named = |id| Choice {
        session: Some(id),
        ..Default::default()
    };
    assert_eq!(of(named("session"))?.unwrap().id, "session-one");
    assert!(of(named("unknown-session")).is_err() && of(named("s")).is_err());
    assert_eq!(of(last("claude"))?.unwrap().id, "session-one");
    assert!(of(last("codex"))?.is_none() && of(last("other")).is_err());
    // Another folder has no session, but the harness was used here.
    assert!(find(&f.db, other, Choice::default())?.is_none());
    assert!(find(&f.db, other, last("claude"))?.is_some());
    // An agent of another project does not get to see this repository.
    let mut r = Request {
        session: of(last("claude"))?,
        root: other.into(),
        only_root: true,
        ..Default::default()
    };
    let (p, _) = current(&f.db, &f.cfg, &mut r)?;
    assert!(p.text.contains("first thing") && !p.text.contains("## Repository"));
    assert!(clock(now() * 1000).starts_with("20"));
    Ok(())
}

#[test]
fn a_digest_has_a_fixed_size() -> Result<()> {
    let mut f = Fixture::new()?;
    f.say(Kind::Prompt, "Write a parser for the config format")?;
    f.run(
        "cargo test nested",
        Some("error: nested tables are not supported"),
    )?;
    let small = digest::digest(&f.db, &f.cfg, &f.db.session("session-one")?.unwrap())?;
    assert!(small.tokens < 1200 && small.cut == 0, "{}", small.tokens);
    for n in 0..90 {
        f.say(
            Kind::Prompt,
            &format!("Request {n}, token={SECRET}: {}", "words ".repeat(300)),
        )?;
        f.run(&format!("cargo build part{n}"), None)?;
        f.say(
            Kind::Reply,
            &format!("Conclusion {n}: {}", "details ".repeat(200)),
        )?;
    }
    f.say(Kind::Prompt, "Finish the last part")?;
    let d = digest::digest(&f.db, &f.cfg, &f.db.session("session-one")?.unwrap())?;
    assert!((15_000..=25_000).contains(&d.tokens), "{}", d.tokens);
    for part in [
        "GOAL: Write a parser",
        "USER: Request 0,",
        "USER: Finish the last part",
        "AGENT: Conclusion 89",
        "FAILED AND NEVER WORKED LATER:\n- cargo test nested",
        "entries left out]",
        "## Did not work",
    ] {
        assert!(d.text.contains(part), "{part}");
    }
    assert!(d.cut > 60 && !d.text.contains("ghp_"));
    // Nothing gets past the limit, whatever the settings are.
    f.cfg.handoff.digest_max_tokens = 5000;
    let d = digest::digest(&f.db, &f.cfg, &f.db.session("session-one")?.unwrap())?;
    assert!(d.tokens <= 5100, "{}", d.tokens);
    Ok(())
}
#[test]
fn what_happened_after_a_summary_is_added() -> Result<()> {
    let mut f = Fixture::new()?;
    f.say(Kind::Prompt, "Write a parser for the config format")?;
    f.say(Kind::Prompt, "Use a hand-written lexer")?;
    f.say(
        Kind::Reply,
        "The old conclusion is long enough to be shown. "
            .repeat(5)
            .as_str(),
    )?;
    let upto = f.ts;
    f.db.summarize(&hub_store::Summary {
        session: "session-one".into(),
        ts: upto,
        upto,
        model: "small-model".into(),
        body: "## State\nThe lexer works.\n\n## Decisions\nNo generator, because of speed.".into(),
        ..Default::default()
    })?;
    f.say(Kind::Prompt, "Now support nested tables")?;
    f.run(
        "cargo test nested",
        Some("error: nested tables are not supported"),
    )?;
    fs::write(f.root.join("src/lib.rs"), "fn nested() {}\n")?;
    let t = f.packet()?.text;
    for part in [
        "(by small-model)",
        "No generator, because of speed.",
        "First request: Write a parser",
        "**Latest request**, turn 3: Now support nested",
        "`cargo test nested` failed in turn 3",
        "+fn nested() {}",
    ] {
        assert!(t.contains(part), "{part}\n{t}");
    }
    // The summary stands for these.
    assert!(
        !t.contains("hand-written") && !t.contains("old conclusion"),
        "{t}"
    );
    // The next digest goes on from there.
    let d = digest::digest(&f.db, &f.cfg, &f.db.session("session-one")?.unwrap())?;
    assert!(d.text.contains("which you replace") && d.text.contains("nested tables"));
    assert!(!d.text.contains("old conclusion"));
    Ok(())
}
#[test]
fn a_limit_saves_one_handoff() -> Result<()> {
    let mut f = Fixture::new()?;
    f.say(Kind::Prompt, "Write a parser for the config format")?;
    f.ts = millis() - 5000;
    f.say(Kind::Limit, "You've hit your 5-hour limit")?;
    let seen = Seen {
        first: f.ts,
        last: f.ts,
        limited: Some(f.ts),
        ..Default::default()
    };
    f.db.seen("session-one", "claude", &seen, None)?;
    shadows(&f.cfg)?;
    shadows(&f.cfg)?;
    let session = f.db.session("session-one")?;
    assert!(shadow(&f.db, &f.cfg, session, &f.root, millis())?.is_none());
    let files: Vec<_> = fs::read_dir(place(&f.cfg, &hub_trace::project(&f.root)))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| !p.ends_with("INDEX.md"))
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(deliver::read(&files[0]).contains("The agent stopped at"));
    Ok(())
}
