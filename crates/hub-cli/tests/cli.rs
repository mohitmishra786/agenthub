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
