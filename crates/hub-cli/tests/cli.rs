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
        // Normal, whatever the pressure on this machine is.
        .env("AGENTHUB_TEST_PRESSURE", "/dev/null")
        .env_remove("AGENTHUB_RELAY")
        .env_remove("AGENTHUB_DELEGATE_DEPTH")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("GEMINI_CLI_HOME")
        .env_remove("XDG_DATA_HOME");
    cmd
}
/// A project folder. Agents refuse to start in the home directory itself.
fn work(home: &Path) -> Result<std::path::PathBuf> {
    let dir = home.join("work");
    fs::create_dir_all(&dir)?;
    Ok(dir)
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
    assert_eq!(
        init["result"]["serverInfo"],
        json!({"name":"hub","version":env!("CARGO_PKG_VERSION")})
    );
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
    let result = hub(dir.path())
        .env_remove("AGENTHUB_MOCK_MOLI_BLOCK")
        .args(["bench", "--mock"])
        .output()?;
    ensure!(result.status.success(), "{result:?}");
    let v: Value = serde_json::from_slice(&result.stdout)?;
    assert_eq!(v["mock"], true);
    assert_eq!(v["cold"].as_array().unwrap().len(), 2);
    assert_eq!(v["hydration"]["urls"], 20);
    assert_eq!(v["interactions"].as_array().unwrap().len(), 6);
    assert_eq!(v["fidelity"].as_array().unwrap().len(), 10);
    assert_eq!(v["escalation"]["re_rendered"], json!([true, false, true]));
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
        .current_dir(work(home)?)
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
        (600, 3072, 2458)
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

fn turn(home: &Path, args: &[&str], msb: &Path) -> Result<std::process::Output> {
    let mut child = hub(home)
        .current_dir(home.join("project"))
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("PNPM_CONFIG_STORE_DIR")
        .env_remove("SCCACHE_DIR")
        .env("UV_CACHE_DIR", home.join("override"))
        .env("TEST_SECRET", "private")
        .env("MEMCAGE_MSB", msb)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    writeln!(child.stdin.take().unwrap(), "hello")?;
    Ok(child.wait_with_output()?)
}
#[test]
fn shared_caches_and_throwaway_clone() -> Result<()> {
    let t = tempfile::tempdir()?;
    let home = t.path().canonicalize()?;
    let project = home.join("project");
    fs::create_dir(&project)?;
    fs::write(project.join("file"), "original")?;
    configure(
        &home,
        "claude",
        "native",
        r#"
set -eu
test -z "${TEST_SECRET:-}"
test -d "$SCCACHE_DIR" && test -d "$PNPM_CONFIG_STORE_DIR" || exit 1
test "$UV_CACHE_DIR" = "$HOME/override"
test -d "$CARGO_TARGET_DIR"
test "$(cat file)" = original
echo changed >file
printf '{"result":"%s"}\n' "$CARGO_TARGET_DIR"
"#,
    )?;
    let mut targets = Vec::new();
    for _ in 0..2 {
        let out = turn(
            &home,
            &["--profile", "build", "--clone"],
            &home.join("missing"),
        )?;
        ensure!(out.status.success(), "{out:?}");
        if cfg!(target_os = "linux") {
            assert!(String::from_utf8_lossy(&out.stderr).contains("Copied workspace"));
        }
        targets.push(String::from_utf8(out.stdout)?);
        assert_eq!(fs::read_to_string(project.join("file"))?, "original");
        assert_eq!(fs::read_dir(home.join("runtime/scratch"))?.count(), 0);
    }
    assert!(!targets[0].trim().is_empty());
    assert_eq!(targets[0], targets[1]);
    fs::create_dir(project.join(".ssh"))?;
    let out = turn(&home, &["--clone"], &home.join("missing"))?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("credential-containing"));
    Ok(())
}
#[test]
fn vm_command_and_no_native_fallback() -> Result<()> {
    let t = tempfile::tempdir()?;
    let home = t.path().canonicalize()?;
    fs::create_dir(home.join("project"))?;
    configure(&home, "claude", "native", "touch host-executed")?;
    let msb = home.join("msb");
    let args = ["--sandbox", "example/linux:1"];
    let failed = turn(&home, &args, &msb)?;
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("MEMCAGE_MSB"));
    fs::write(
        &msb,
        r#"#!/bin/sh
echo "$@" > "$HOME/args"
echo '{"result":"vm"}'
"#,
    )?;
    fs::set_permissions(&msb, fs::Permissions::from_mode(0o700))?;
    let out = turn(&home, &args, &msb)?;
    ensure!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8(out.stdout)?.trim(), "vm");
    let line = fs::read_to_string(home.join("args"))?;
    for arg in [
        "--net none",
        "--mount-dir",
        "--memory 3072M",
        "CARGO_TARGET_DIR=",
        "example/linux:1 -- /bin/sh",
    ] {
        assert!(line.contains(arg), "{line}");
    }
    assert!(!home.join("project/host-executed").exists());
    Ok(())
}

#[test]
fn gc_skips_missing_roots() -> Result<()> {
    let t = tempfile::tempdir()?;
    for args in [&["gc", "--dry-run"][..], &["gc"][..]] {
        let report = run(t.path(), args)?;
        for part in ["archive", "orphans", "scratch", "cache"] {
            assert_eq!(report[part]["skipped"], true);
        }
        assert_eq!(t.path().read_dir()?.count(), 0);
    }
    Ok(())
}

#[test]
fn gc_respects_live_locks_and_previews_crash_recovery() -> Result<()> {
    let t = tempfile::tempdir()?;
    let home = t.path();
    let mut child = session(home)?;
    let active = run(home, &["gc", "--dry-run"])?;
    assert_eq!(active["orphans"]["supervised"], 1);
    assert_eq!(active["scratch"]["removed"], 0);
    assert!(active["cache"]["in_use"].as_u64().unwrap() >= 4);
    assert_eq!(active["cache"]["cap_bytes"], 10_u64 << 30);
    child.kill()?;
    child.wait()?;
    let preview = run(home, &["gc", "--dry-run"])?;
    assert_eq!(preview["scratch"]["removed"], 1);
    assert_eq!(count(home)?, 1);
    assert_eq!(home.join("runtime/scratch").read_dir()?.count(), 1);
    let swept = run(home, &["gc"])?;
    assert_eq!(swept["scratch"]["removed"], 1);
    assert_eq!(swept["cache"]["in_use"], 0);
    assert_eq!(count(home)?, 0);
    assert_eq!(home.join("runtime/scratch").read_dir()?.count(), 0);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_footprint_and_vm_pressure() -> Result<()> {
    assert!(memcage_watchdog::footprint::phys_footprint_bytes(std::process::id() as i32)? > 0);
    memcage_watchdog::pressure::current_level()?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn macos_build_denies_credentials_and_runtime_state() -> Result<()> {
    let t = tempfile::tempdir()?;
    let home = t.path().canonicalize()?;
    fs::create_dir(home.join("project"))?;
    configure(
        &home,
        "claude",
        "native",
        r#"
set -eu
echo allowed > writable
for file in .ssh/test .aws/test .gnupg/test Library/Keychains/test runtime/leases.db state/state.db state/blobs/test; do
    if cat "$HOME/$file" >/dev/null 2>&1; then exit 1; fi
done
echo '{"result":"confined"}'
"#,
    )?;
    for dir in [".ssh", ".aws", ".gnupg", "Library/Keychains", "state/blobs"] {
        let path = home.join(dir);
        fs::create_dir_all(&path)?;
        fs::write(path.join("test"), "private")?;
    }
    let out = turn(&home, &["--profile", "build"], &home.join("missing"))?;
    ensure!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8(out.stdout)?.trim(), "confined");
    assert_eq!(
        fs::read_to_string(home.join("project/writable"))?.trim(),
        "allowed"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn live_vm_when_configured() -> Result<()> {
    let Ok(image) = std::env::var("AGENTHUB_TEST_IMAGE") else {
        return Ok(());
    };
    let Ok(msb) = memcage_microvm::backend::MsbBackend::locate() else {
        eprintln!("VM boot skipped (msb unavailable)");
        return Ok(());
    };
    if image.is_empty() {
        eprintln!("VM boot skipped (no AGENTHUB_TEST_IMAGE)");
        return Ok(());
    }
    let t = tempfile::tempdir()?;
    // Its sockets need paths below 104 bytes, which the usual temporary folder of
    // macOS exceeds.
    let vm = tempfile::tempdir_in("/private/tmp")?;
    fs::create_dir(t.path().join("project"))?;
    configure(
        t.path(),
        "claude",
        "native",
        r#"test "$(uname)" = Linux && echo '{"result":"guest"}'"#,
    )?;
    let mut child = hub(t.path())
        .current_dir(t.path().join("project"))
        .env("MEMCAGE_MSB", msb.program())
        .env("MSB_HOME", vm.path())
        .args(["--sandbox", &image])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    writeln!(child.stdin.take().unwrap(), "hello")?;
    let out = child.wait_with_output()?;
    ensure!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8(out.stdout)?.trim(), "guest");
    Ok(())
}

/// `hub attach --raw claude`, where `claude` is a shell script.
fn raw(dir: &Path, script: &str) -> Result<Command> {
    let tool = dir.join("claude");
    fs::write(&tool, format!("#!/bin/sh\n{script}\n"))?;
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700))?;
    let mut cmd = hub(dir);
    cmd.env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .args(["attach", "--raw", "claude"]);
    Ok(cmd)
}
fn repository(dir: &Path) -> Result<()> {
    let commit = "init -q && git -c user.name=t -c user.email=t@example.org commit -q --allow-empty -m first";
    let status = Command::new("sh")
        .args(["-c", &format!("git {commit}")])
        .current_dir(dir)
        .status()?;
    ensure!(status.success(), "git failed");
    Ok(())
}
fn capsules(home: &Path) -> Result<Vec<(String, bool)>> {
    let db = hub_store::Store::open(&home.join("state"))?;
    let mut rows = db.db.prepare("SELECT id,partial FROM capsules")?;
    Ok(rows
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?)
}
#[test]
fn raw_attach_uses_a_leased_pty() -> Result<()> {
    let t = tempfile::tempdir()?;
    let out = raw(
        t.path(),
        "test -t 0 && test -t 1 && test -t 2 && stty size && echo own > /dev/tty",
    )?
    .output()?;
    ensure!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout)?;
    assert_eq!(text.lines().collect::<Vec<_>>(), ["24 80", "own"]);
    assert_eq!(count(t.path())?, 0);
    Ok(())
}
#[test]
fn raw_attach_follows_the_size_of_the_terminal() -> Result<()> {
    use rustix::termios::{Winsize, tcsetwinsize};
    let size = |ws_row, ws_col| Winsize {
        ws_row,
        ws_col,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let t = tempfile::tempdir()?;
    let pty = nix::pty::openpty(None, None)?;
    tcsetwinsize(&pty.slave, size(31, 101))?;
    // The prompt has no newline, and has to be visible anyway.
    let script = "trap 'stty size; exit 0' WINCH\nstty size\nprintf 'prompt> '\nwhile :; do sleep 0.02; done";
    let mut child = raw(t.path(), script)?
        .stdin(pty.slave.try_clone()?)
        .stdout(pty.slave.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let mut screen = BufReader::new(fs::File::from(pty.master.try_clone()?));
    let mut line = String::new();
    screen.read_line(&mut line)?;
    assert_eq!(line.trim(), "31 101");
    let mut prompt = Vec::new();
    screen.read_until(b'>', &mut prompt)?;
    assert_eq!(prompt, b"prompt>");
    tcsetwinsize(&pty.master, size(42, 142))?;
    let hub = nix::unistd::Pid::from_raw(child.id().cast_signed());
    nix::sys::signal::kill(hub, nix::sys::signal::Signal::SIGWINCH)?;
    line.clear();
    screen.read_line(&mut line)?;
    assert_eq!(line.trim(), "42 142");
    assert!(child.wait()?.success());
    assert_eq!(count(t.path())?, 0);
    Ok(())
}
#[test]
fn raw_attach_explains_why_the_agent_ended() -> Result<()> {
    let t = tempfile::tempdir()?;
    let out = raw(t.path(), "echo last words; exit 3")?.output()?;
    assert!(!out.status.success());
    assert_eq!(String::from_utf8(out.stdout)?.trim(), "last words");
    let error = String::from_utf8(out.stderr)?;
    assert!(
        error.contains("claude ended with exit status: 3"),
        "{error}"
    );
    fs::write(t.path().join("claude"), "#!/no/such/shell\n")?;
    let out = hub(t.path())
        .env("PATH", format!("{}:/usr/bin:/bin", t.path().display()))
        .args(["attach", "--raw", "claude"])
        .output()?;
    let error = String::from_utf8(out.stderr)?;
    assert!(error.contains("claude did not start"), "{error}");
    assert_eq!(count(t.path())?, 0);
    Ok(())
}
#[test]
fn only_critical_pressure_ends_an_agent_in_use() -> Result<()> {
    let t = tempfile::tempdir()?;
    repository(&work(t.path())?)?;
    let level = t.path().join("pressure");
    fs::write(&level, "warning")?;
    let out = raw(t.path(), "sleep 1; echo done")?
        .current_dir(work(t.path())?)
        .env("AGENTHUB_TEST_PRESSURE", &level)
        .output()?;
    ensure!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8(out.stdout)?.trim(), "done");

    fs::write(&level, "critical")?;
    let out = raw(t.path(), "sleep 60")?
        .current_dir(work(t.path())?)
        .env("AGENTHUB_TEST_PRESSURE", &level)
        .output()?;
    assert!(!out.status.success());
    let error = String::from_utf8(out.stderr)?;
    let saved = capsules(t.path())?;
    assert_eq!(saved.len(), 1);
    assert!(
        error.contains(
            "claude was terminated because the memory pressure of the system became critical"
        ) && error.contains(&saved[0].0),
        "{error}"
    );
    assert_eq!(count(t.path())?, 0);
    Ok(())
}
/// Reads the messages of a shell until it reports a hibernation.
fn hibernation(messages: &mut impl BufRead) -> Result<String> {
    for line in messages.lines() {
        let line = line?;
        if line.contains("hibernated because") {
            return Ok(line);
        }
    }
    anyhow::bail!("the agent did not hibernate")
}
#[test]
fn unused_agents_hibernate() -> Result<()> {
    for reason in ["idle", "pressure"] {
        let t = tempfile::tempdir()?;
        let home = t.path();
        repository(&work(home)?)?;
        configure(home, "codex", "acp", ACP)?;
        let level = home.join("pressure");
        // Present from the start, as on a machine that is always busy.
        fs::write(&level, "warning")?;
        if reason == "idle" {
            let path = home.join("state/config.toml");
            let text = fs::read_to_string(&path)?;
            fs::write(
                &path,
                text.replace("harness_idle = 600", "harness_idle = 2"),
            )?;
        }
        let mut child = hub(home)
            .current_dir(work(home)?)
            .env("AGENTHUB_TEST_PRESSURE", &level)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().unwrap();
        writeln!(input, "hi")?;
        let mut ready = String::new();
        BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut ready)?;
        assert_eq!(ready.trim(), "hello");
        assert_eq!(count(home)?, 1);
        if reason == "pressure" {
            // Lower pressure counts after two seconds.
            fs::write(&level, "normal")?;
            std::thread::sleep(std::time::Duration::from_millis(2500));
            assert_eq!(count(home)?, 1);
            fs::write(&level, "warning")?;
        }
        let mut messages = BufReader::new(child.stderr.take().unwrap());
        let line = hibernation(&mut messages)?;
        assert!(line.contains(reason), "{line}");
        assert_eq!(count(home)?, 0);
        let saved = capsules(home)?;
        assert_eq!(saved.len(), 1);
        assert!(
            !saved[0].1 && line.contains(&saved[0].0),
            "{line} {saved:?}"
        );
        drop(input);
        assert!(child.wait()?.success());
    }
    Ok(())
}
#[test]
fn an_agent_that_disappears_is_explained_and_replaced() -> Result<()> {
    let t = tempfile::tempdir()?;
    let home = t.path();
    let body = "read -r a\necho '{\"id\":1,\"result\":{}}'\nread -r b\necho '{\"id\":2,\"result\":{\"sessionId\":\"s\"}}'\nread -r c\nexit 7";
    configure(home, "codex", "acp", body)?;
    let mut child = hub(home)
        .current_dir(work(home)?)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    writeln!(child.stdin.take().unwrap(), "one\ntwo\n/quit")?;
    let out = child.wait_with_output()?;
    let error = String::from_utf8(out.stderr)?;
    // Each prompt got a new agent, which said how it ended.
    assert_eq!(
        error.matches("codex ended with exit status: 7").count(),
        2,
        "{error}"
    );
    assert_eq!(count(home)?, 0);
    Ok(())
}

fn records(home: &Path) -> Result<i64> {
    Ok(
        hub_store::rusqlite::Connection::open(home.join("state/state.db"))?.query_row(
            "SELECT count(*) FROM records",
            [],
            |r| r.get(0),
        )?,
    )
}
#[test]
fn daemon_stops_on_signals_during_a_backlog() -> Result<()> {
    use std::time::{Duration, Instant};
    for signal in ["-TERM", "-INT"] {
        let dir = tempfile::tempdir()?;
        let logs = dir.path().join(".claude/projects/project");
        fs::create_dir_all(&logs)?;
        fs::write(
            logs.join("s.jsonl"),
            "{\"sessionId\":\"s\"}\n".repeat(200_000),
        )?;
        let mut child = hub(dir.path())
            .arg("daemon")
            .stderr(Stdio::piped())
            .spawn()?;
        let start = Instant::now();
        while records(dir.path()).unwrap_or(0) == 0 {
            if let Some(status) = child.try_wait()? {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut text)?;
                // The fixed OTLP port belongs to a daemon outside this test.
                if text.contains("in use") {
                    eprintln!("skipped: port 4318 is taken");
                    return Ok(());
                }
                anyhow::bail!("daemon exited with {status}: {text}");
            }
            ensure!(start.elapsed() < Duration::from_secs(30), "no progress");
            std::thread::sleep(Duration::from_millis(20));
        }
        Command::new("kill")
            .args([signal, &child.id().to_string()])
            .status()?;
        let start = Instant::now();
        while child.try_wait()?.is_none() {
            if start.elapsed() > Duration::from_secs(5) {
                child.kill()?;
                child.wait()?;
                anyhow::bail!("daemon ignored {signal}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(child.wait()?.success());
        assert!(records(dir.path())? < 200_000);
    }
    Ok(())
}

#[test]
fn once_trains_after_backfill_and_vacuum_is_explicit() -> Result<()> {
    let t = tempfile::tempdir()?;
    let dir = t.path().join(".claude/projects/demo");
    fs::create_dir_all(&dir)?;
    let mut log = fs::File::create(dir.join("sample.jsonl"))?;
    for i in 0..1000 {
        writeln!(
            log,
            "{}",
            json!({"sessionId":"demo","number":i,"message":{"content":"Structured events contain paths, contextual data, observations, file names, output and trigger details. ".repeat(4)}})
        )?;
    }
    drop(log);
    let out = hub(t.path()).args(["daemon", "--once"]).output()?;
    ensure!(out.status.success(), "{out:?}");
    assert!(t.path().join("state/blobs/dicts/current").is_file());
    let plan = run(t.path(), &["gc", "--vacuum", "--dry-run"])?;
    assert_eq!(plan["vacuum"]["requested"], true);
    assert!(plan["vacuum"]["after_bytes"].is_null());
    let done = run(t.path(), &["gc", "--vacuum"])?;
    assert!(done["vacuum"]["after_bytes"].is_number());
    assert_eq!(run(t.path(), &["stats"])?["by_source"][0]["records"], 1000);
    Ok(())
}

#[test]
fn moli_advertised_host_file_block_is_required_by_mock() -> Result<()> {
    let t = tempfile::tempdir()?;
    let result = hub(t.path())
        .env("AGENTHUB_MOCK_MOLI_BLOCK", "1")
        .args(["bench", "--mock"])
        .output()?;
    ensure!(result.status.success(), "{result:?}");
    let v: Value = serde_json::from_slice(&result.stdout)?;
    assert_eq!(v["soak"]["reaped"], true);
    Ok(())
}
