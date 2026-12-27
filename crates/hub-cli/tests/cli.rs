//! Run the public binary with isolated state and no service credentials.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};

fn hub(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hub"));
    cmd.env("HOME", dir)
        .env("AGENTHUB_HOME", dir.join("state"))
        .env("MEMCAGE_STATE_DIR", dir.join("runtime"))
        .env("MEMCAGE_CACHE_DIR", dir.join("cache"))
        .env_remove("AGENTHUB_CONTROL")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("GEMINI_CLI_HOME")
        .env_remove("XDG_DATA_HOME");
    cmd
}
fn run(dir: &Path, args: &[&str]) -> Result<Value> {
    let out = hub(dir).args(args).output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}
#[test]
fn end_to_end_log_and_export() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let logs = home.join(".claude/projects/project");
    fs::create_dir_all(&logs)?;
    fs::write(
        logs.join("session.jsonl"),
        concat!(
            r#"{"sessionId":"example","password":"never-show","message":{"usage":{"input_tokens":9,"output_tokens":6}}}"#,
            "\n"
        ),
    )?;
    for _ in 0..2 {
        assert!(hub(home).args(["daemon", "--once"]).status()?.success())
    }
    let stats = run(home, &["stats"])?;
    assert_eq!(stats["by_source"][0]["records"], 1);
    assert_eq!(stats["by_source"][0]["tokens_in"], 9);
    let row = run(home, &["export"])?;
    assert!(row.get("body").is_none());
    let full = run(home, &["export", "--include-blobs"])?;
    assert!(!full.to_string().contains("never-show"));
    assert_eq!(full["redactions"]["field"], 1);
    for (name, mode) in [
        ("state", 0o700),
        ("state/config.toml", 0o600),
        ("state/state.db", 0o600),
        ("state/blobs", 0o700),
    ] {
        assert_eq!(
            fs::metadata(home.join(name))?.permissions().mode() & 0o777,
            mode
        );
    }
    Ok(())
}
#[test]
fn mcp_stdio() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut child = hub(dir.path())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}})
    )?;
    let init: Value = serde_json::from_str(&output.next().unwrap()?)?;
    assert!(init["result"]["capabilities"]["tools"].is_object());
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )?;
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}})
    )?;
    let reply: Value = serde_json::from_str(&output.next().unwrap()?)?;
    assert_eq!(reply["result"]["tools"].as_array().unwrap().len(), 11);
    drop(input);
    assert!(child.wait()?.success());
    Ok(())
}
#[test]
fn loopback_benchmarks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let v = run(dir.path(), &["bench", "--mock"])?;
    assert_eq!(v["mock"], true);
    assert_eq!(v["cold"].as_array().unwrap().len(), 2);
    assert_eq!(v["hydration"]["urls"], 20);
    assert_eq!(v["interactions"].as_array().unwrap().len(), 6);
    assert_eq!(v["fidelity"].as_array().unwrap().len(), 10);
    assert_eq!(v["soak"]["navigations"], 80);
    assert_eq!(v["soak"]["screenshots"], 20);
    assert_eq!(v["soak"]["reaped"], true);
    Ok(())
}

#[test]
fn cold_session_start_does_not_initialize_storage() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let result = hub(temp.path()).args(["hook", "SessionStart"]).output()?;
    assert!(result.status.success());
    assert!(result.stdout.is_empty());
    assert!(!temp.path().join("state").exists());
    Ok(())
}

fn configure(home: &Path, harness: &str, mode: &str, body: &str) -> Result<()> {
    let mut cfg = hub_schema::Config::open(home.join("state"))?;
    cfg.harness = harness.into();
    let commands = if mode == "acp" {
        &mut cfg.acp
    } else {
        &mut cfg.native
    };
    commands.insert(
        harness.into(),
        vec!["/bin/sh".into(), "-c".into(), body.into()],
    );
    fs::write(cfg.home.join("config.toml"), toml::to_string(&cfg)?)?;
    Ok(())
}
const ACP: &str = r#"
read -r init
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
read -r session
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"one"}}'
for id in 3 4; do
    read -r prompt || exit
    echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hello"}}}}'
    echo '{"jsonrpc":"2.0","id":'$id',"result":{"stopReason":"end_turn"}}'
done
read -r wait
"#;

fn session(home: &Path) -> Result<std::process::Child> {
    configure(home, "codex", "acp", ACP)?;
    let mut child = hub(home)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    writeln!(child.stdin.as_mut().unwrap(), "hi")?;
    let mut ready = String::new();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut ready)?;
    assert_eq!(ready.trim(), "hello");
    Ok(child)
}
fn count(home: &Path) -> Result<i64> {
    Ok(
        hub_store::rusqlite::Connection::open(home.join("runtime/leases.db"))?.query_row(
            "SELECT count(*) FROM leases",
            [],
            |r| r.get(0),
        )?,
    )
}
#[test]
fn typed_exchange_and_failed_switch() -> Result<()> {
    let t = tempfile::tempdir()?;
    let home = t.path();
    let mut child = session(home)?;
    let db = hub_store::rusqlite::Connection::open(home.join("runtime/leases.db"))?;
    assert_eq!(
        db.query_row(
            "SELECT idle_ttl_secs,hard_limit_mb,soft_limit_mb FROM leases",
            [],
            |r| Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?
            ))
        )?,
        (0, 4096, 3277)
    );
    // No VCS repository here. Snapshot failure must leave the same ACP session alive.
    writeln!(child.stdin.take().unwrap(), "/switch gemini\nagain")?;
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout)?.trim(), "hello");
    assert_eq!(count(home)?, 0);
    let store = hub_store::Store::open(&home.join("state"))?;
    let id: String = store
        .db
        .query_row("SELECT id FROM capsules WHERE partial=1", [], |r| r.get(0))?;
    assert_eq!(hub_capsule::read(&store, &id)?.goal, "again");
    Ok(())
}
#[test]
fn startup_sweeps_crashed_owner() -> Result<()> {
    let t = tempfile::tempdir()?;
    let home = t.path();
    let mut child = session(home)?;
    assert_eq!(count(home)?, 1);
    child.kill()?;
    child.wait()?;
    let out = hub(home).args(["daemon", "--once"]).output()?;
    ensure!(out.status.success(), "{out:?}");
    assert_eq!(count(home)?, 0);
    let db = hub_store::Store::open(&home.join("state"))?;
    assert_eq!(
        db.db
            .query_row("SELECT count(*) FROM leases", [], |r| r.get::<_, i64>(0))?,
        0
    );
    Ok(())
}
#[test]
fn native_structured_fallback() -> Result<()> {
    let t = tempfile::tempdir()?;
    configure(t.path(), "claude", "native", r#"echo '{"result":"ok"}'"#)?;
    let mut child = hub(t.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    writeln!(child.stdin.take().unwrap(), "hello")?;
    let out = child.wait_with_output()?;
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout)?.trim(), "ok");
    assert_eq!(count(t.path())?, 0);
    Ok(())
}
#[test]
fn linked_spans() -> Result<()> {
    let t = tempfile::tempdir()?;
    let home = t.path();
    configure(home, "claude", "native", r#"echo '{"result":"done"}'"#)?;
    let store = hub_store::Store::open(&home.join("state"))?;
    let id = hub_capsule::snapshot(&store, home, "p", "review", true)?;
    let mut child = hub(home)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}})
    )?;
    output.next().unwrap()?;
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )?;
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"delegate","arguments":{"harness":"claude","mode":"review","capsule_id":id}}})
    )?;
    let reply: Value = serde_json::from_str(&output.next().unwrap()?)?;
    let v: Value = serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(v["summary"], "done");
    assert_ne!(v["span_id"], v["parent_span_id"]);
    assert_eq!(
        store.db.query_row(
            "SELECT count(*) FROM records WHERE session=?",
            [v["trace_id"].as_str().unwrap()],
            |r| r.get::<_, i64>(0)
        )?,
        2
    );
    drop(input);
    assert!(child.wait()?.success());
    Ok(())
}
