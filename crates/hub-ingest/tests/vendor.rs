use anyhow::Result;
use hub_adapters::discovery;
use hub_ingest::tail::{scan, tail};
use hub_schema::{Config, HarnessKind::*};
use hub_store::Store;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

struct Fixture {
    _dir: tempfile::TempDir,
    db: Store,
    path: PathBuf,
}
impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let db = Store::open(&dir.path().join("state"))?;
        let path = dir.path().join("rollout-test.jsonl");
        Ok(Self {
            _dir: dir,
            db,
            path,
        })
    }
    fn append(&self, data: &str) -> Result<()> {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?
            .write_all(data.as_bytes())?;
        tail(&self.db, Codex, &self.path, false, false)
    }
    fn count(&self, sql: &str) -> Result<i64> {
        Ok(self.db.db.query_row(sql, [], |r| r.get(0))?)
    }
    fn state(&self, id: &str) -> Result<String> {
        Ok(self
            .db
            .db
            .query_row("SELECT state FROM turn_states WHERE turn_id=?", [id], |r| {
                r.get(0)
            })?)
    }
    fn old(&self) -> Result<()> {
        fs::OpenOptions::new()
            .write(true)
            .open(&self.path)?
            .set_modified(SystemTime::now() - Duration::from_secs(700))?;
        Ok(())
    }
    fn prune(&self, dry: bool) -> Result<()> {
        tail(&self.db, Codex, &self.path, true, dry)
    }
}
const START: &str = concat!(
    r#"{"type":"session_meta","payload":{"id":"session"}}"#,
    "\n",
    r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"a"}}"#,
    "\n"
);
const COMPLETE: &str =
    "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"a\"}}\n";

#[test]
fn completed_turn() -> Result<()> {
    let f = Fixture::new()?;
    f.append(START)?;
    f.append(COMPLETE)?;
    assert_eq!(f.state("a")?, "completed");
    assert_eq!(
        f.count("SELECT count(*) FROM records WHERE session='session'")?,
        3
    );
    Ok(())
}
#[test]
fn error_survives_terminal_marker() -> Result<()> {
    let f = Fixture::new()?;
    f.append(START)?;
    f.append("{\"type\":\"event_msg\",\"payload\":{\"type\":\"error\",\"turn_id\":\"a\",\"message\":\"timeout\"}}\n")?;
    f.append(COMPLETE)?;
    assert_eq!(f.state("a")?, "failed");
    Ok(())
}
#[test]
fn failed_completion() -> Result<()> {
    let f = Fixture::new()?;
    f.append(START)?;
    f.append("{\"type\":\"turn_complete\",\"turn_id\":\"a\",\"error\":{\"code\":500}}\n")?;
    assert_eq!(f.state("a")?, "failed");
    Ok(())
}
#[test]
fn explicit_abort() -> Result<()> {
    let f = Fixture::new()?;
    f.append(START)?;
    f.append("{\"type\":\"turn_aborted\",\"turn_id\":\"a\",\"reason\":\"interrupted\"}\n")?;
    assert_eq!(f.state("a")?, "aborted");
    Ok(())
}
#[test]
fn ambiguous_abort() -> Result<()> {
    let f = Fixture::new()?;
    f.append(START)?;
    f.append("{\"type\":\"turn_aborted\",\"turn_id\":\"a\"}\n")?;
    assert_eq!(f.state("a")?, "unknown");
    Ok(())
}
#[test]
fn uncorrelated_completion_cannot_finish_turn() -> Result<()> {
    let f = Fixture::new()?;
    f.append(START)?;
    f.append("{\"type\":\"turn_complete\"}\n")?;
    assert_eq!(f.state("a")?, "incomplete");
    Ok(())
}
#[test]
fn older_completion_cannot_close_new_turn() -> Result<()> {
    let f = Fixture::new()?;
    f.append(START)?;
    f.append(COMPLETE)?;
    f.append("{\"type\":\"turn_started\",\"turn_id\":\"b\"}\n")?;
    f.append(COMPLETE)?;
    assert_eq!(f.state("a")?, "completed");
    assert_eq!(f.state("b")?, "incomplete");
    f.old()?;
    f.prune(false)?;
    assert!(f.path.exists());
    Ok(())
}
#[test]
fn torn_write_resumes_at_same_byte() -> Result<()> {
    let f = Fixture::new()?;
    f.append(START)?;
    f.append(COMPLETE.trim_end())?;
    assert_eq!(f.count("SELECT off FROM checkpoints")?, START.len() as i64);
    assert_eq!(f.state("a")?, "incomplete");
    f.old()?;
    f.prune(false)?;
    assert!(f.path.exists());
    f.append("\n")?;
    assert_eq!(f.state("a")?, "completed");
    Ok(())
}
#[test]
fn complete_corrupt_lines_never_pruned_or_archived() -> Result<()> {
    let f = Fixture::new()?;
    f.append(START)?;
    f.append("{private-text}\n")?;
    fs::OpenOptions::new()
        .append(true)
        .open(&f.path)?
        .write_all(b"\xff\n")?;
    f.append(COMPLETE)?;
    f.old()?;
    f.prune(false)?;
    f.prune(false)?;
    assert_eq!(f.state("a")?, "completed");
    assert_eq!(f.count("SELECT count(*) FROM corruptions WHERE line IN (3,4) AND class IN ('invalid_json','invalid_utf8')")?,2);
    assert_eq!(f.count("SELECT count(*) FROM records")?, 3);
    assert!(f.db.search("private-text", 10)?.is_empty());
    assert!(f.path.exists());
    Ok(())
}
#[test]
fn oversized_record_does_not_stall_next_line() -> Result<()> {
    let f = Fixture::new()?;
    f.append(START)?;
    f.append(&"x".repeat(4 * 1024 * 1024 + 10))?;
    assert_eq!(f.count("SELECT count(*) FROM corruptions")?, 0);
    f.append(&format!("\n{COMPLETE}"))?;
    assert_eq!(
        f.count("SELECT count(*) FROM corruptions WHERE class='oversized'")?,
        1
    );
    assert_eq!(f.state("a")?, "completed");
    Ok(())
}
#[test]
fn fallback_key_survives_inode_replacement() -> Result<()> {
    let f = Fixture::new()?;
    f.append(START)?;
    fs::rename(&f.path, f.path.with_extension("old"))?;
    f.append(START)?;
    assert_eq!(f.count("SELECT count(*) FROM activities")?, 2);
    Ok(())
}
#[test]
fn dry_run_keeps_verified_bytes() -> Result<()> {
    let f = Fixture::new()?;
    f.append(START)?;
    f.append(COMPLETE)?;
    f.old()?;
    f.prune(true)?;
    assert_eq!(fs::read_to_string(&f.path)?, format!("{START}{COMPLETE}"));
    Ok(())
}
#[test]
fn hardlinked_log_never_pruned() -> Result<()> {
    let f = Fixture::new()?;
    f.append("{}\n")?;
    f.old()?;
    fs::hard_link(&f.path, f.path.with_extension("link"))?;
    f.prune(false)?;
    assert_eq!(fs::read(&f.path)?, b"{}\n");
    Ok(())
}
#[test]
fn changed_archive_never_deleted() -> Result<()> {
    let f = Fixture::new()?;
    f.append("{}\n{\"a\":1}\n")?;
    fs::write(&f.path, "{}\n{\"a\":2}\n")?;
    f.old()?;
    assert!(f.prune(false).is_err());
    assert_eq!(fs::read_to_string(&f.path)?, "{}\n{\"a\":2}\n");
    Ok(())
}
#[test]
fn nested_subagent_parent() -> Result<()> {
    let f = Fixture::new()?;
    let p = f
        ._dir
        .path()
        .join("projects/project/parent/subagents/agent-a.jsonl");
    fs::create_dir_all(p.parent().unwrap())?;
    fs::write(&p, "{\"sessionId\":\"child\"}\n")?;
    assert!(discovery::accepts(ClaudeCode, &p, false));
    tail(&f.db, ClaudeCode, &p, false, false)?;
    assert_eq!(f.count("SELECT count(*) FROM records JOIN activities ON id=record_id WHERE session='child' AND parent_session='parent'")?,1);
    Ok(())
}
#[test]
fn gemini_merges_copies_and_unique_tails() -> Result<()> {
    let f = Fixture::new()?;
    let root = f._dir.path().join("tmp");
    let legacy = root.join("d".repeat(64)).join("chats/session-a.json");
    let new = root.join("short/chats/session-a.jsonl");
    for p in [&legacy, &new] {
        fs::create_dir_all(p.parent().unwrap())?;
        assert!(discovery::accepts(GeminiCli, p, false));
    }
    fs::write(
        &legacy,
        r#"{"sessionId":"s","messages":[{"id":"same","tokens":{"input":7}},{"id":"old"}]}"#,
    )?;
    fs::write(
        &new,
        concat!(
            r#"{"sessionId":"s","id":"same","tokens":{"input":7}}"#,
            "\n",
            r#"{"id":"new"}"#,
            "\n"
        ),
    )?;
    for p in [&legacy, &new, &new, &legacy] {
        tail(&f.db, GeminiCli, p, false, false)?;
    }
    assert_eq!(
        f.count("SELECT count(*) FROM records WHERE session='s'")?,
        3
    );
    assert_eq!(f.count("SELECT sum(tin) FROM records")?, 7);
    Ok(())
}
#[test]
fn codex_discovery_excludes_history() {
    assert!(discovery::accepts(
        Codex,
        Path::new("sessions/2026/01/31/rollout-a.jsonl"),
        false
    ));
    assert!(!discovery::accepts(
        Codex,
        Path::new("history/history.jsonl"),
        true
    ));
    assert!(!discovery::accepts(
        Codex,
        Path::new("sessions/rollout-a.jsonl"),
        false
    ));
}
#[test]
fn explicit_roots_override_defaults() -> Result<()> {
    let f = Fixture::new()?;
    fs::write(&f.path, START)?;
    let mut cfg = Config {
        home: f._dir.path().join("state"),
        ..Default::default()
    };
    for h in discovery::HARNESSES {
        cfg.logs.insert(h.name().into(), vec![]);
    }
    cfg.logs.insert("codex".into(), vec![f.path.clone()]);
    scan(&cfg, false)?;
    assert_eq!(f.state("a")?, "incomplete");
    Ok(())
}
#[test]
fn unknown_opencode_schema_is_read_only() -> Result<()> {
    let f = Fixture::new()?;
    let p = f.path.with_extension("db");
    for sql in [
        "CREATE TABLE other(x);",
        "CREATE TABLE message(renamed TEXT);",
        "DROP TABLE message; CREATE TABLE message(session_id,data,extra);
        INSERT INTO message VALUES(1,2,3),('s','bad',1),('s','{}',42);",
    ] {
        rusqlite::Connection::open(&p)?.execute_batch(sql)?;
        let before = fs::read(&p)?;
        tail(&f.db, OpenCode, &p, false, false)?;
        assert_eq!(before, fs::read(&p)?);
        for suffix in ["db-wal", "db-shm", "db-journal"] {
            assert!(!p.with_extension(suffix).exists());
        }
    }
    assert_eq!(f.count("SELECT count(*) FROM records")?, 1);
    Ok(())
}

const ROLLOUT: &str = concat!(
    r#"{"type":"session_meta","payload":{"id":"child","session_id":"root"}}"#,
    "\n",
    r#"{"type":"event_msg","payload":{"type":"token_count","info":null}}"#,
    "\n",
    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10},"last_token_usage":{"input_tokens":10,"cached_input_tokens":8,"output_tokens":2}}}}"#,
    "\n",
    r#"{"type":"token_usage_record","payload":{"session_id":"root","thread_id":"child","usage":{"input_tokens":10,"output_tokens":2}}}"#,
    "\n",
    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10},"last_token_usage":{"input_tokens":10,"cached_input_tokens":8,"output_tokens":2}}}}"#,
    "\n",
    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":25},"last_token_usage":{"input_tokens":15,"cached_input_tokens":8,"output_tokens":3}}}}"#,
    "\n"
);
#[test]
fn codex_counts_each_response_once_for_the_subagent() -> Result<()> {
    let f = Fixture::new()?;
    f.append(ROLLOUT)?;
    assert_eq!(f.count("SELECT count(*) FROM records")?, 6);
    assert_eq!(f.count("SELECT sum(tin) FROM records")?, 25);
    assert_eq!(f.count("SELECT sum(tout) FROM records")?, 5);
    assert_eq!(
        f.count("SELECT count(*) FROM records WHERE session='child'")?,
        6
    );
    Ok(())
}
#[test]
fn compressed_rollout_continues_the_plain_one() -> Result<()> {
    let f = Fixture::new()?;
    let split = ROLLOUT.len() / 2;
    let split = split + ROLLOUT[split..].find('\n').unwrap() + 1;
    f.append(&ROLLOUT[..split])?;
    let packed = f.path.with_extension("jsonl.zst");
    fs::write(&packed, zstd::encode_all(ROLLOUT.as_bytes(), 3)?)?;
    fs::remove_file(&f.path)?;
    for _ in 0..2 {
        tail(&f.db, Codex, &packed, true, false)?;
    }
    assert_eq!(f.count("SELECT count(*) FROM records")?, 6);
    assert_eq!(f.count("SELECT sum(tin) FROM records")?, 25);
    assert!(packed.exists());
    let day = Path::new("/h/.codex/sessions/2026/12/28");
    assert!(discovery::accepts(
        Codex,
        &day.join("rollout-x.jsonl.zst"),
        false
    ));
    assert!(!discovery::accepts(
        Codex,
        &day.join("rollout-x.zst"),
        false
    ));
    assert!(!discovery::accepts(
        ClaudeCode,
        Path::new("/h/projects/p/x.jsonl.zst"),
        true
    ));
    Ok(())
}
#[test]
fn claude_usage_repeated_per_content_block_counts_once() -> Result<()> {
    let f = Fixture::new()?;
    let p = f.path.with_file_name("claude.jsonl");
    // Both IDs look random, so redaction masks them to the same text.
    let row = |id: &str, block: &str| {
        format!(
            "{{\"sessionId\":\"s\",\"message\":{{\"id\":\"{id}\",\"content\":\"{block}\",\"usage\":{{\"input_tokens\":1,\"cache_read_input_tokens\":100,\"cache_creation_input_tokens\":10,\"output_tokens\":7}}}}}}\n"
        )
    };
    let (a, b) = (
        "msg_01Xk9QzT4vBn7RtYw2LpHd8s",
        "msg_01Ae3RuY6iOo0PsDf5GhJk2L",
    );
    assert_eq!(hub_redact::clean(a), hub_redact::clean(b));
    fs::write(&p, [row(a, "one"), row(a, "two"), row(b, "three")].concat())?;
    tail(&f.db, ClaudeCode, &p, false, false)?;
    assert_eq!(f.count("SELECT count(*) FROM records")?, 3);
    assert_eq!(f.count("SELECT sum(tin) FROM records")?, 222);
    assert_eq!(f.count("SELECT sum(tout) FROM records")?, 14);
    Ok(())
}
#[test]
fn opencode_session_message_layout() -> Result<()> {
    let f = Fixture::new()?;
    let p = f.path.with_extension("db");
    let fresh = hub_schema::now() * 1000;
    rusqlite::Connection::open(&p)?.execute_batch(&format!(
        r#"CREATE TABLE session_message(id text PRIMARY KEY,session_id text NOT NULL,type text NOT NULL,seq integer,time_created integer,time_updated integer NOT NULL,data text NOT NULL);
        CREATE TABLE session_part(message_id text,session_id text,ordinal integer,type text,data text);
        INSERT INTO session_message VALUES
        ('m1','ses_4kQz8XvB2mNc7RtYw1LpHd9s','user',1,0,0,'{{"text":"question"}}'),
        ('m2','ses_4kQz8XvB2mNc7RtYw1LpHd9s','assistant',2,0,{fresh},'{{"time":{{"completed":5}},"content":[],"tokens":{{"input":2,"output":3,"reasoning":4,"cache":{{"read":10,"write":1}}}}}}'),
        ('m3','ses_9aWe3RtY6uIo0PsDf5GhJk2L','assistant',1,0,{fresh},'{{"time":{{"created":5}}}}'),
        ('m4','ses_9aWe3RtY6uIo0PsDf5GhJk2L','user',2,0,0,'{{"text":"later"}}');
        INSERT INTO session_part VALUES('m2','s',1,'text','{{"text":"second"}}'),('m2','s',0,'text','{{"text":"first password=hidden"}}');"#
    ))?;
    let before = fs::read(&p)?;
    tail(&f.db, OpenCode, &p, false, false)?;
    assert_eq!(before, fs::read(&p)?);
    // Only the unfinished response waits. Later rows are already searchable.
    assert_eq!(f.count("SELECT count(*) FROM records")?, 3);
    assert_eq!(f.count("SELECT count(*) FROM opencode_pending")?, 1);
    let blob: String = f.db.db.query_row(
        "SELECT blob FROM records WHERE tin=13 AND tout=7",
        [],
        |r| r.get(0),
    )?;
    let body = String::from_utf8(f.db.get(&blob)?)?;
    assert!(body.find("first").unwrap() < body.find("second").unwrap());
    assert!(!body.contains("hidden"));
    rusqlite::Connection::open(&p)?.execute(
        r#"UPDATE session_message SET data='{"time":{"completed":6},"tokens":{"input":5}}' WHERE id='m3'"#,
        [],
    )?;
    tail(&f.db, OpenCode, &p, false, false)?;
    assert_eq!(f.count("SELECT count(*) FROM records")?, 4);
    assert_eq!(f.count("SELECT sum(tin) FROM records")?, 18);
    assert_eq!(f.count("SELECT count(DISTINCT session) FROM records")?, 2);
    Ok(())
}
#[test]
fn backlog_of_one_harness_does_not_starve_another() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut cfg = Config::open(dir.path().join("state"))?;
    let backlog = dir.path().join("backlog.jsonl");
    fs::write(&backlog, "{\"sessionId\":\"s\"}\n".repeat(400))?;
    let rollout = dir.path().join("rollout-a.jsonl");
    fs::write(&rollout, ROLLOUT)?;
    // Without explicit roots the scan would read the logs of the current user.
    for name in ["gemini", "opencode"] {
        cfg.logs.insert(name.into(), vec![]);
    }
    cfg.logs.insert("claude".into(), vec![backlog]);
    cfg.logs.insert("codex".into(), vec![rollout]);
    let count = |origin: &str| -> Result<i64> {
        Ok(Store::open(&cfg.home)?.db.query_row(
            "SELECT count(*) FROM records WHERE origin=?",
            [origin],
            |r| r.get(0),
        )?)
    };
    let slice = Some(Duration::from_millis(40));
    assert!(!hub_ingest::tail::pass(&cfg, false, slice, None)?);
    assert!(count("claude")? < 400);
    let mut turns = 0;
    while !hub_ingest::tail::pass(&cfg, false, slice, None)? {
        turns += 1;
        assert!(turns < 5000);
    }
    assert_eq!((count("claude")?, count("codex")?), (400, 6));
    // A shutdown request ends the pass before any further work.
    let stop = std::sync::atomic::AtomicBool::new(true);
    assert!(!hub_ingest::tail::pass(&cfg, false, None, Some(&stop))?);
    Ok(())
}

/// A Claude row whose content is far larger than one record may be.
fn large_claude_row() -> String {
    let text = "ordinary words fill this result ".repeat(170_000);
    format!(
        r#"{{"sessionId":"big","type":"assistant","message":{{"id":"m1","content":[{{"type":"text","text":"password=hunter2 {text}"}}],"usage":{{"input_tokens":11,"cache_read_input_tokens":4,"output_tokens":5}}}}}}"#
    )
}
#[test]
fn oversized_record_keeps_session_usage_and_an_excerpt() -> Result<()> {
    let f = Fixture::new()?;
    let row = large_claude_row();
    assert!(row.len() > 5 << 20);
    fs::write(&f.path, format!("{row}\n{{\"sessionId\":\"big\"}}\n"))?;
    let read = || tail(&f.db, ClaudeCode, &f.path, false, false);
    read()?;
    read()?;
    assert_eq!(f.count("SELECT count(*) FROM corruptions")?, 0);
    assert_eq!(
        f.count("SELECT count(*) FROM records WHERE session='big'")?,
        2
    );
    assert_eq!(f.count("SELECT sum(tin) FROM records")?, 15);
    assert_eq!(f.count("SELECT sum(tout) FROM records")?, 5);
    assert_eq!(
        f.count("SELECT count(*) FROM records WHERE truncated AND off=1+(SELECT min(off)-1 FROM records)")?,
        1
    );
    assert_eq!(f.db.stats()?["by_source"][0]["truncated"], 1);
    let mut lines = vec![];
    f.db.export(&mut lines, true)?;
    let lines = String::from_utf8(lines)?;
    let first: serde_json::Value = serde_json::from_str(lines.lines().next().unwrap())?;
    assert_eq!(first["truncated"], true);
    let body = first["body"].as_str().unwrap();
    assert!(body.len() < 20_000 && body.contains("ordinary words") && body.contains("[truncated"));
    assert!(!lines.contains("hunter2"));
    // The original is the only complete copy.
    f.old()?;
    tail(&f.db, ClaudeCode, &f.path, true, false)?;
    assert!(f.path.exists());
    Ok(())
}
#[test]
fn oversized_opencode_message_is_shortened() -> Result<()> {
    let f = Fixture::new()?;
    let p = f.path.with_extension("db");
    let fresh = hub_schema::now() * 1000;
    let db = rusqlite::Connection::open(&p)?;
    db.execute_batch(
        "CREATE TABLE session_message(id text PRIMARY KEY,session_id text NOT NULL,type text NOT NULL,time_updated integer NOT NULL,data text NOT NULL);
         CREATE TABLE session_part(message_id text,ordinal integer,data text);",
    )?;
    let long = "a long tool result ".repeat(300_000);
    let usage = r#""time":{"completed":5},"tokens":{"input":2,"output":3,"cache":{"read":10}}"#;
    for (id, data) in [
        ("parts", format!("{{{usage}}}")),
        (
            "data",
            format!(r#"{{"text":"api_key=hidden {long}",{usage}}}"#),
        ),
    ] {
        db.execute(
            "INSERT INTO session_message VALUES(?,'s','assistant',?,?)",
            rusqlite::params![id, fresh, data],
        )?;
    }
    for (n, text) in ["first", &long, "last"].iter().enumerate() {
        db.execute(
            "INSERT INTO session_part VALUES('parts',?,?)",
            rusqlite::params![n as i64, format!(r#"{{"text":"{text}"}}"#)],
        )?;
    }
    drop(db);
    tail(&f.db, OpenCode, &p, false, false)?;
    assert_eq!(f.count("SELECT count(*) FROM records WHERE truncated")?, 2);
    assert_eq!(f.count("SELECT sum(tin) FROM records")?, 24);
    let mut lines = vec![];
    f.db.export(&mut lines, true)?;
    let lines = String::from_utf8(lines)?;
    assert!(lines.len() < 60_000 && !lines.contains("hidden"));
    let parts = lines.lines().next().unwrap();
    assert!(parts.contains("first") && parts.contains("last") && parts.contains("[truncated"));
    Ok(())
}
#[test]
fn a_scan_packs_what_it_archived() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let logs = dir.path().join("logs");
    fs::create_dir(&logs)?;
    let mut text = String::new();
    for i in 0..1500 {
        text += &format!(
            "{{\"sessionId\":\"s\",\"n\":{i},\"text\":\"{}\"}}\n",
            format!("step {i} read file number {} ", i * 7 % 311).repeat(20)
        );
    }
    fs::write(logs.join("a.jsonl"), text)?;
    let mut cfg = Config::open(dir.path().join("state"))?;
    for name in ["codex", "gemini", "opencode"] {
        cfg.logs.insert(name.into(), vec![]);
    }
    cfg.logs.insert("claude".into(), vec![logs]);
    scan(&cfg, false)?;
    let db = Store::open(&cfg.home)?;
    let storage = &db.stats()?["storage"];
    let packed = storage["packed"]["blobs"].as_i64().unwrap();
    assert!(packed > 1000, "{storage}");
    // The rest does not fill a frame yet. Dictionaries are files, too.
    assert!(storage["blobs"]["files"].as_i64().unwrap() < 1510 - packed);
    let mut lines = vec![];
    db.export(&mut lines, true)?;
    assert_eq!(lines.split(|b| *b == b'\n').count(), 1501);
    Ok(())
}
