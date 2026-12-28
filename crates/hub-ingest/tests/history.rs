//! All input lives in private fixture roots. No default vendor discovery.
use anyhow::Result;
use hub_ingest::tail::scan;
use hub_schema::Config;
use hub_store::Store;
use rusqlite::Connection;
use std::{
    fs,
    io::Write,
    path::Path,
    time::{Duration, SystemTime},
};

fn config(root: &Path, extra: &str) -> Result<Config> {
    let home = root.join("state");
    fs::create_dir(&home)?;
    fs::write(
        home.join("config.toml"),
        format!(
            "[logs]\nclaude=[{root:?}]\ncodex=[{root:?}]\ngemini=[{root:?}]\nopencode=[]\n{extra}"
        ),
    )?;
    let mut cfg = Config::open(home)?;
    // Keep the three vendor discovery scopes disjoint.
    for name in ["claude", "codex", "gemini"] {
        fs::create_dir(root.join(name))?;
        cfg.logs.insert(name.into(), vec![root.join(name)]);
    }
    Ok(cfg)
}
fn old(path: &Path) -> Result<()> {
    fs::File::open(path)?.set_modified(SystemTime::now() - Duration::from_secs(10 * 86400))?;
    Ok(())
}
fn count(cfg: &Config) -> Result<i64> {
    Ok(Store::open(&cfg.home)?
        .db
        .query_row("select count(*) from records", [], |r| r.get(0))?)
}
#[test]
fn skips_initial_history_keeps_partial_line_and_accepts_backdated_files() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path();
    let mut cfg = config(root, "")?;
    assert_eq!(cfg.logs.backfill_days, 7);
    assert!(cfg.logs["opencode"].is_empty());
    let paths = [
        "claude/log.jsonl",
        "codex/rollout-demo.jsonl",
        "gemini/session-test.jsonl",
    ];
    for name in paths {
        let p = root.join(name);
        fs::write(&p, "{\"sessionId\":\"s\",\"id\":\"old\"}\n{\"id\":\"torn")?;
        old(&p)?;
    }
    scan(&cfg, false)?;
    assert_eq!(count(&cfg)?, 0);
    for name in paths {
        let p = root.join(name);
        writeln!(fs::OpenOptions::new().append(true).open(&p)?, "\"}}")?;
        old(&p)?;
        let fresh = p.with_file_name(
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .replace(".jsonl", "-fresh.jsonl"),
        );
        fs::write(&fresh, "{\"id\":\"new\"}\n")?;
        old(&fresh)?;
    }
    scan(&cfg, false)?;
    scan(&cfg, false)?;
    assert_eq!(count(&cfg)?, 6);
    cfg.prune = true;
    scan(&cfg, false)?;
    for name in paths {
        assert!(root.join(name).exists())
    }
    Ok(())
}
#[test]
fn overrides_keep_existing_arrays_and_gemini_uses_message_boundary() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path();
    let cfg = config(
        root,
        "tail_only=true\n[logs.overrides.codex]\nbackfill_days=0\ntail_only=false",
    )?;
    let p = root.join("gemini/session-a.json");
    fs::write(&p, r#"{"sessionId":"g","messages":[{"id":"1"}]}"#)?;
    let codex = root.join("codex/rollout-old.jsonl");
    fs::write(&codex, "{}\n")?;
    old(&codex)?;
    let log = root.join("claude/log.jsonl");
    fs::write(&log, "{}\n")?;
    scan(&cfg, false)?;
    assert_eq!(count(&cfg)?, 1);
    fs::write(p, r#"{"sessionId":"g","messages":[{"id":"1"},{"id":"2"}]}"#)?;
    writeln!(fs::OpenOptions::new().append(true).open(log)?, "{{}}")?;
    scan(&cfg, false)?;
    assert_eq!(count(&cfg)?, 3);
    Ok(())
}

#[test]
fn live_wal_filters_by_message_time_and_revisits_in_place_completion() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path();
    let mut cfg = config(root, "")?;
    let p = root.join("opencode.db");
    cfg.logs.insert("opencode".into(), vec![p.clone()]);
    let db = Connection::open(&p)?;
    db.execute_batch("PRAGMA journal_mode=WAL;PRAGMA wal_autocheckpoint=0;
        CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,time_updated INTEGER,data TEXT);
        CREATE TABLE session_part(message_id TEXT,ordinal INTEGER,data TEXT);
        INSERT INTO session_message VALUES('old','a','user',1000,'{}');
        PRAGMA wal_checkpoint(TRUNCATE);")?;
    let now = hub_schema::now() * 1000;
    let second = Connection::open(&p)?;
    second.execute("INSERT INTO session_message VALUES('current','a','assistant',?,'{\"time\":{},\"tokens\":{\"input\":33}}')",[now])?;
    second.execute(
        "INSERT INTO session_message VALUES('other','b','user',?,'{}')",
        [now],
    )?;
    db.execute_batch(
        "BEGIN IMMEDIATE; INSERT INTO session_message VALUES('pending','b','user',1000,'{}');",
    )?;
    let snapshot = || -> Result<Vec<Vec<u8>>> {
        Ok(["opencode.db", "opencode.db-wal", "opencode.db-shm"]
            .iter()
            .map(|f| fs::read(root.join(f)))
            .collect::<std::io::Result<_>>()?)
    };
    let before = snapshot()?;
    scan(&cfg, false)?;
    assert_eq!(before, snapshot()?);
    assert_eq!(count(&cfg)?, 1);
    db.execute_batch("COMMIT; UPDATE session_message SET data='{\"time\":{\"completed\":11},\"tokens\":{\"input\":7,\"output\":4}}' WHERE id='current';
        INSERT INTO session_part VALUES('current',0,'{\"text\":\"walSentinel\",\"password\":\"hidden\"}');")?;
    let before = snapshot()?;
    scan(&cfg, false)?;
    scan(&cfg, false)?;
    assert_eq!(before, snapshot()?);
    assert_eq!(count(&cfg)?, 3);
    let store = Store::open(&cfg.home)?;
    assert_eq!(store.stats()?["by_source"][0]["tokens_in"], 7);
    assert_eq!(store.stats()?["by_source"][0]["tokens_out"], 4);
    assert_eq!(store.search("walSentinel", 1)?.len(), 1);
    assert!(store.search("hidden", 1)?.is_empty());
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    scan(&cfg, false)?;
    assert_eq!(count(&cfg)?, 3);
    Ok(())
}

#[test]
fn compressed_rollout_and_incomplete_tail_survive_first_scan() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path();
    let cfg = config(root, "tail_only=true")?;
    let log = root.join("codex/rollout-a.jsonl");
    fs::write(&log, "{\"id\":\"earlier\"}\n{\"id\":\"incom")?;
    scan(&cfg, false)?;
    let packed = log.with_extension("jsonl.zst");
    fs::write(
        &packed,
        zstd::encode_all(&b"{\"id\":\"earlier\"}\n{\"id\":\"incomplete\"}\n"[..], 1)?,
    )?;
    fs::remove_file(log)?;
    scan(&cfg, false)?;
    scan(&cfg, false)?;
    assert_eq!(count(&cfg)?, 1);
    let store = Store::open(&cfg.home)?;
    assert_eq!(store.search("incomplete", 1)?.len(), 1);
    assert!(store.search("earlier", 1)?.is_empty());
    Ok(())
}

#[test]
fn legacy_timestamp_filter_and_new_db_after_inventory() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path();
    let mut cfg = config(root, "")?;
    let dir = root.join("dbs");
    fs::create_dir(&dir)?;
    cfg.logs.insert("opencode".into(), vec![dir.clone()]);
    let make = |name: &str| -> Result<()> {
        Connection::open(dir.join(name))?.execute_batch(
            "CREATE TABLE message(session_id TEXT,data TEXT,time_updated INTEGER);
        INSERT INTO message VALUES('old','{}',1000);",
        )?;
        Ok(())
    };
    make("one.db")?;
    scan(&cfg, false)?;
    assert_eq!(count(&cfg)?, 0);
    make("two.db")?;
    scan(&cfg, false)?;
    assert_eq!(count(&cfg)?, 1);
    Ok(())
}
