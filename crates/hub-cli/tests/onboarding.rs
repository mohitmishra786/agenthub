//! Black-box onboarding checks isolate discovery, working directory, credentials and state.
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

fn hub(home: &TempDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hub"));
    cmd.env_clear()
        .env("HOME", home.path())
        .env("PATH", home.path().join("bin"))
        .env("AGENTHUB_HOME", home.path().join("state"))
        .current_dir(home.path());
    cmd
}
fn doctor(cmd: &mut Command, code: i32) -> Result<Value> {
    let o = cmd.args(["doctor", "--json"]).output()?;
    assert_eq!(o.status.code(), Some(code), "{o:?}");
    let v: Value = serde_json::from_slice(&o.stdout)?;
    assert_eq!(v["version"], 1);
    assert_eq!(v["ok"], code == 0);
    for check in v["checks"].as_array().unwrap() {
        for field in ["name", "status", "detail", "remediation"] {
            assert!(check[field].is_string())
        }
    }
    Ok(v)
}
fn check<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap()
}
fn state(home: &TempDir) -> Result<std::path::PathBuf> {
    let path = home.path().join("state");
    fs::create_dir(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    Ok(path)
}
#[test]
fn doctor_empty_home_does_not_initialize() -> Result<()> {
    let home = tempfile::tempdir()?;
    let v = doctor(hub(&home).env_remove("AGENTHUB_HOME"), 0)?;
    for name in [
        "permissions",
        "sqlite",
        "cli.claude",
        "logs.gemini",
        "vcs.git",
        "vcs.jj",
        "browser.moli",
        "browser.chrome-headless-shell",
    ] {
        assert_eq!(check(&v, name)["status"], "warning");
    }
    assert!(
        check(&v, "memcage")["detail"]
            .as_str()
            .unwrap()
            .contains("v0.1.1")
    );
    assert!(
        check(&v, "otlp")["detail"]
            .as_str()
            .unwrap()
            .contains("127.0.0.1:4318")
    );
    assert_eq!(check(&v, "memcage")["status"], "ok");
    for name in [
        "memcage.ri_phys_footprint",
        "memcage.pressure",
        "memcage.seatbelt",
        "memcage.clonefile",
    ] {
        if cfg!(target_os = "macos") {
            assert_eq!(check(&v, name)["status"], "ok");
        } else {
            assert!(
                check(&v, name)["detail"]
                    .as_str()
                    .unwrap()
                    .contains("UnsupportedPlatform")
            );
        }
    }
    assert_eq!(fs::read_dir(home.path())?.count(), 0);
    Ok(())
}
#[test]
fn doctor_present_only_credentials() -> Result<()> {
    let home = tempfile::tempdir()?;
    for json in [true, false] {
        let mut cmd = hub(&home);
        cmd.env("EXA_API_KEY", "never-echo-this").arg("doctor");
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output()?;
        assert!(out.status.success());
        assert!(!String::from_utf8_lossy(&out.stdout).contains("never-echo-this"));
        assert!(out.stderr.is_empty());
        if json {
            let v: Value = serde_json::from_slice(&out.stdout)?;
            assert_eq!(check(&v, "env.EXA_API_KEY")["status"], "ok");
            assert_eq!(check(&v, "env.BRAVE_API_KEY")["status"], "warning");
        }
    }
    Ok(())
}
#[test]
fn doctor_reports_unsafe_permissions_without_chmod() -> Result<()> {
    let home = tempfile::tempdir()?;
    let path = state(&home)?;
    let config = path.join("config.toml");
    fs::write(&config, "prune = false")?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    for mode in [0o755, 0o700] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        let v = doctor(&mut hub(&home), 1)?;
        assert_eq!(check(&v, "permissions")["status"], "error");
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, mode);
        assert_eq!(fs::metadata(&config)?.permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::read_dir(&path)?.count(), 1);
    }
    Ok(())
}
#[test]
fn doctor_validates_sqlite_without_sidecars() -> Result<()> {
    let home = tempfile::tempdir()?;
    assert!(hub(&home).arg("stats").output()?.status.success());
    let path = home.path().join("state");
    let bytes = fs::read(path.join("state.db"))?;
    let v = doctor(&mut hub(&home), 0)?;
    assert_eq!(check(&v, "sqlite")["status"], "ok");
    assert!(!path.join("state.db-shm").exists() && !path.join("state.db-wal").exists());
    assert_eq!(bytes, fs::read(path.join("state.db"))?);
    Ok(())
}
/// Everything about the files in a folder that a read-only command must keep.
type Entry = (String, u64, u32, i64, Vec<u8>);
fn contents(dir: &Path) -> Result<Vec<Entry>> {
    use std::os::unix::fs::MetadataExt;
    let mut files = vec![];
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let m = path.symlink_metadata()?;
        let bytes = if m.is_file() {
            fs::read(&path)?
        } else {
            vec![]
        };
        let modified = m.mtime() * 1_000_000_000 + m.mtime_nsec();
        files.push((
            path.display().to_string(),
            m.ino(),
            m.mode(),
            modified,
            bytes,
        ));
    }
    files.sort();
    Ok(files)
}
#[test]
fn doctor_reads_a_database_in_use_without_changing_it() -> Result<()> {
    let home = tempfile::tempdir()?;
    let dir = state(&home)?;
    let live = hub_store::Store::open(&dir)?;
    // The daemon is in the middle of a transaction.
    live.db
        .execute_batch("BEGIN IMMEDIATE; CREATE TABLE extra(id);")?;
    let healthy = |home: &tempfile::TempDir, expected: &str| -> Result<()> {
        let before = contents(&home.path().join("state"))?;
        let v = doctor(&mut hub(home), 0)?;
        let result = check(&v, "sqlite");
        assert_eq!(result["status"], "ok");
        assert!(
            result["detail"].as_str().unwrap().contains(expected),
            "{result}"
        );
        assert_eq!(check(&v, "permissions")["status"], "ok");
        assert_eq!(before, contents(&home.path().join("state"))?);
        Ok(())
    };
    healthy(&home, "including the WAL")?;
    live.db
        .execute_batch("ROLLBACK; PRAGMA wal_autocheckpoint=0; CREATE TABLE extra(id);")?;

    // The same files without a living writer, as after a crash.
    for (names, expected) in [
        (
            ["state.db", "state.db-wal", "state.db-shm"].as_slice(),
            "including the WAL",
        ),
        (&["state.db", "state.db-wal"], "private copy"),
    ] {
        let crashed = tempfile::tempdir()?;
        let copy = state(&crashed)?;
        for name in names {
            fs::copy(dir.join(name), copy.join(name))?;
        }
        healthy(&crashed, expected)?;
    }

    // Damage that only the WAL contains is found.
    live.db.execute_batch("DROP TABLE search;")?;
    let v = doctor(&mut hub(&home), 1)?;
    assert_eq!(check(&v, "sqlite")["status"], "error");
    Ok(())
}
#[test]
fn doctor_bad_db_is_actionable() -> Result<()> {
    let home = tempfile::tempdir()?;
    let file = state(&home)?.join("state.db");
    fs::write(&file, "broken")?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    let v = doctor(&mut hub(&home), 1)?;
    assert_eq!(check(&v, "sqlite")["status"], "error");
    assert_eq!(fs::read_to_string(&file)?, "broken");
    Ok(())
}
#[test]
fn doctor_invalid_config_never_echoes_source() -> Result<()> {
    let home = tempfile::tempdir()?;
    let file = state(&home)?.join("config.toml");
    fs::write(&file, "not valid secret-input")?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    let v = doctor(&mut hub(&home), 1)?;
    assert_eq!(check(&v, "config")["status"], "error");
    assert!(!v.to_string().contains("secret-input"));
    Ok(())
}
#[test]
fn doctor_discovers_tools_without_executing_them() -> Result<()> {
    let home = tempfile::tempdir()?;
    let bin = home.path().join("bin");
    fs::create_dir(&bin)?;
    for name in [
        "moli",
        "chrome-headless-shell",
        "git",
        "jj",
        "claude",
        "codex",
        "opencode",
        "gemini",
    ] {
        let file = bin.join(name);
        fs::write(&file, "#!/bin/sh\necho bad > executed")?;
        fs::set_permissions(file, fs::Permissions::from_mode(0o700))?;
    }
    let v = doctor(&mut hub(&home), 0)?;
    for name in [
        "browser.moli",
        "browser.chrome-headless-shell",
        "vcs.git",
        "vcs.jj",
        "cli.claude",
        "cli.codex",
        "cli.opencode",
        "cli.gemini",
    ] {
        assert_eq!(check(&v, name)["status"], "ok");
    }
    assert!(!home.path().join("executed").exists());
    Ok(())
}
#[test]
fn vendor_home_discovery_shared_by_doctor_and_daemon() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path().join("overridden");
    let cmd = || {
        let mut c = hub(&home);
        for var in [
            "CODEX_HOME",
            "GEMINI_CLI_HOME",
            "CLAUDE_CONFIG_DIR",
            "XDG_DATA_HOME",
        ] {
            c.env(var, &root);
        }
        c
    };
    for file in [
        "projects/foo/main.jsonl",
        "projects/foo/main/subagents/a.jsonl",
        "sessions/2026/02/03/rollout-1.jsonl",
        "tmp/foo/chats/session-a.jsonl",
        "history/history.jsonl",
    ] {
        let p = root.join(file);
        fs::create_dir_all(p.parent().unwrap())?;
        fs::write(p, "{\"sessionId\":\"test\"}\n")?;
    }
    fs::create_dir(root.join("opencode"))?;
    let db = root.join("opencode/opencode.db");
    hub_store::rusqlite::Connection::open(db)?.execute_batch(
        "CREATE TABLE message(session_id,data);INSERT INTO message VALUES('s','{}');",
    )?;
    let v = doctor(&mut cmd(), 0)?;
    for name in ["logs.codex", "logs.gemini", "logs.claude", "logs.opencode"] {
        assert_eq!(check(&v, name)["status"], "ok");
    }
    assert!(cmd().args(["daemon", "--once"]).output()?.status.success());
    let out = cmd().arg("export").output()?;
    assert_eq!(String::from_utf8(out.stdout)?.lines().count(), 5);
    Ok(())
}
#[test]
fn dry_run_default_preserves_live_configs() -> Result<()> {
    let home = tempfile::tempdir()?;
    fs::write(home.path().join(".claude.json"), "keep")?;
    let first = hub(&home).arg("init").output()?;
    let second = hub(&home).args(["init", "--dry-run"]).output()?;
    assert!(first.status.success() && second.status.success());
    assert_eq!(first.stdout, second.stdout);
    let preview = String::from_utf8(first.stdout)?;
    for phrase in [
        "claude mcp add",
        "~/.codex/config.toml",
        "~/.gemini/settings.json",
        "opencode.json",
        "AfterTool --format gemini-json",
        "127.0.0.1:4318",
        "hub mcp",
    ] {
        assert!(preview.contains(phrase));
    }
    assert_eq!(fs::read_dir(home.path())?.count(), 1);
    assert_eq!(
        fs::read_to_string(home.path().join(".claude.json"))?,
        "keep"
    );
    Ok(())
}
fn write(home: &TempDir, path: &Path) -> Result<Output> {
    Ok(hub(home).args(["init", "--write"]).arg(path).output()?)
}
#[test]
fn init_valid_vendor_settings() -> Result<()> {
    let home = tempfile::tempdir()?;
    let dir = home.path().canonicalize()?.join("snippets");
    let out = write(&home, &dir)?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read_dir(&dir)?.count(), 9);
    for entry in fs::read_dir(&dir)? {
        assert_eq!(entry?.metadata()?.permissions().mode() & 0o777, 0o600);
    }
    let read =
        |file: &str| -> Result<Value> { Ok(serde_json::from_slice(&fs::read(dir.join(file))?)?) };
    let claude = read("claude-settings.snippet.json")?;
    let gemini = read("gemini-settings.snippet.json")?;
    for (settings, tool, flag) in [
        (&claude, "PostToolUse", ""),
        (&gemini, "AfterTool", " --format gemini-json"),
    ] {
        assert_eq!(settings["hooks"].as_object().unwrap().len(), 3);
        for event in ["SessionStart", tool, "SessionEnd"] {
            assert_eq!(
                settings["hooks"][event][0]["hooks"][0]["command"],
                format!("hub hook {event}{flag}")
            );
        }
    }
    assert_eq!(gemini["telemetry"]["otlpEndpoint"], "http://127.0.0.1:4318");
    assert_eq!(
        claude["env"]["OTEL_EXPORTER_OTLP_PROTOCOL"],
        "http/protobuf"
    );
    assert_eq!(
        read("claude-mcp.snippet.json")?["mcpServers"]["agenthub"],
        json!({"command":"hub","args":["mcp"]})
    );
    assert_eq!(gemini["mcpServers"]["agenthub"]["command"], "hub");
    assert_eq!(
        read("opencode.snippet.json")?["mcp"]["agenthub"]["command"],
        json!(["hub", "mcp"])
    );
    let plugin = fs::read_to_string(dir.join("opencode-plugin.snippet.txt"))?;
    for part in [
        "export default {",
        "id: \"agenthub\"",
        "setup: async",
        "\"execute.after\"",
        "server: async",
        "\"tool.execute.after\"",
    ] {
        assert!(plugin.contains(part), "missing {part}");
    }
    let config = fs::read_to_string(dir.join("codex.snippet.toml"))?.parse::<toml::Table>()?;
    assert_eq!(
        config["mcp_servers"]["agenthub"]["command"].as_str(),
        Some("hub")
    );
    assert_eq!(
        config["otel"]["exporter"]["otlp-http"]["endpoint"].as_str(),
        Some("http://127.0.0.1:4318/v1/logs")
    );
    assert_eq!(
        read("antigravity-mcp.snippet.json")?["mcpServers"]["agenthub"],
        read("gemini-settings.snippet.json")?["mcpServers"]["agenthub"]
    );
    let skills: hub_schema::Config = toml::from_str(&fs::read_to_string(
        dir.join("agenthub-skills.snippet.toml"),
    )?)?;
    assert!(skills.skills.enabled);
    assert_eq!(skills.skills.read, ["~/team/skills"]);
    assert!(!home.path().join("state").exists());
    Ok(())
}
#[test]
fn init_rejects_parent_and_file_symlinks() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path().canonicalize()?;
    let real = root.join("real");
    fs::create_dir(&real)?;
    symlink(&real, root.join("link"))?;
    for p in ["link", "link/out", "real/../out"] {
        assert!(!write(&home, &root.join(p))?.status.success());
    }
    symlink(
        root.join("missing"),
        real.join("opencode-plugin.snippet.txt"),
    )?;
    assert!(!write(&home, &real)?.status.success());
    assert!(!root.join("missing").exists());
    assert_eq!(fs::read_dir(&real)?.count(), 1);
    Ok(())
}
#[test]
fn init_refuses_overwrite_and_implicit_target() -> Result<()> {
    let home = tempfile::tempdir()?;
    for args in [
        vec!["init", "--write"],
        vec!["init", "--dry-run", "--write", "snippets"],
    ] {
        assert!(!hub(&home).args(args).output()?.status.success());
    }
    let dir = state(&home)?;
    let p = dir.join("codex.snippet.toml");
    fs::write(&p, "keep")?;
    assert!(!write(&home, Path::new("state"))?.status.success());
    assert_eq!(fs::read_to_string(p)?, "keep");
    assert_eq!(fs::read_dir(&dir)?.count(), 1);
    Ok(())
}
fn gemini(home: &TempDir, event: &str, input: &str, success: bool) -> Result<Value> {
    let mut child = hub(home)
        .args(["hook", event, "--format", "gemini-json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if !input.is_empty() {
        child.stdin.take().unwrap().write_all(input.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert_eq!(out.status.success(), success, "{out:?}");
    assert_eq!(out.stderr.is_empty(), success);
    Ok(serde_json::from_slice(&out.stdout)?)
}
#[test]
fn gemini_session_start_fast_path() -> Result<()> {
    let home = tempfile::tempdir()?;
    assert_eq!(gemini(&home, "SessionStart", "", true)?, json!({}));
    assert!(!home.path().join("state").exists());
    let text = "context \"quoted\"\nline";
    let dir = state(&home)?;
    fs::write(dir.join("toc.txt"), text)?;
    // Nothing is known about this project, only about others.
    assert_eq!(gemini(&home, "SessionStart", "", true)?, json!({}));
    let all = ["hook", "SessionStart", "--all-projects"];
    for args in [
        ["--format", "gemini-json"].as_slice(),
        &["--format=gemini-json"],
    ] {
        let out = hub(&home).args(all).args(args).output()?;
        let v: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], text);
    }
    assert_eq!(hub(&home).args(all).output()?.stdout, text.as_bytes());
    fs::create_dir(dir.join("toc"))?;
    let name = format!("toc/{}.txt", hub_trace::repo(home.path()));
    fs::write(dir.join(name), text)?;
    let v = gemini(&home, "SessionStart", "", true)?;
    assert_eq!(v["hookSpecificOutput"]["additionalContext"], text);
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
    Ok(())
}
#[test]
fn gemini_tool_and_end_return_only_json() -> Result<()> {
    let home = tempfile::tempdir()?;
    let input = r#"{"session_id":"s","tool_name":"write_file","summary":"password=hidden"}"#;
    for event in ["AfterTool", "SessionEnd"] {
        assert_eq!(gemini(&home, event, input, true)?, json!({}));
    }
    let v = gemini(&home, "SessionStart", "", true)?;
    assert!(v.to_string().contains("write_file") && !v.to_string().contains("hidden"));
    Ok(())
}
#[test]
fn hook_event_spellings_are_equivalent() -> Result<()> {
    let home = tempfile::tempdir()?;
    let input = r#"{"session_id":"s","tool_name":"write_file"}"#;
    for event in ["post-tool-use", "PostToolUse", "after-tool", "session-end"] {
        assert_eq!(gemini(&home, event, input, true)?, json!({}));
    }
    let v = gemini(&home, "session-start", "", true)?;
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
    let plain = |event: &str| hub(&home).args(["hook", event]).output();
    let text = plain("session-start")?;
    assert!(text.status.success() && !text.stdout.is_empty());
    assert_eq!(text.stdout, plain("SessionStart")?.stdout);
    Ok(())
}
#[test]
fn hooks_without_an_event_return_immediately() -> Result<()> {
    use std::time::{Duration, Instant};
    let home = tempfile::tempdir()?;
    let pty = nix::pty::openpty(None, None)?;
    for event in ["session-start", "PostToolUse", "session-end"] {
        for terminal in [true, false] {
            // The other end of the terminal stays open and never sends anything.
            let stdin = if terminal {
                Stdio::from(pty.slave.try_clone()?)
            } else {
                Stdio::null()
            };
            let mut child = hub(&home)
                .args(["hook", event, "--format", "gemini-json"])
                .stdin(stdin)
                .stdout(Stdio::piped())
                .spawn()?;
            let start = Instant::now();
            while child.try_wait()?.is_none() {
                if start.elapsed() > Duration::from_secs(10) {
                    child.kill()?;
                    panic!("{event} waits for input, terminal: {terminal}");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let out = child.wait_with_output()?;
            assert!(out.status.success());
            assert_eq!(serde_json::from_slice::<Value>(&out.stdout)?, json!({}));
        }
    }
    assert!(!home.path().join("state").exists());
    Ok(())
}
#[test]
fn gemini_invalid_input_still_emits_json() -> Result<()> {
    let home = tempfile::tempdir()?;
    assert_eq!(gemini(&home, "AfterTool", "{bad", false)?, json!({}));
    assert_eq!(gemini(&home, "AfterTool", "{}", false)?, json!({}));
    assert_eq!(gemini(&home, "Unknown", "{}", false)?, json!({}));
    Ok(())
}

#[test]
fn doctor_rejects_linked_state_and_config() -> Result<()> {
    let home = tempfile::tempdir()?;
    let dir = state(&home)?;
    symlink(&dir, home.path().join("other"))?;
    let v = doctor(
        hub(&home).env("AGENTHUB_HOME", home.path().join("other")),
        1,
    )?;
    assert_eq!(check(&v, "permissions")["status"], "error");
    symlink(dir.join("missing"), dir.join("config.toml"))?;
    let v = doctor(&mut hub(&home), 1)?;
    assert_eq!(check(&v, "config")["status"], "error");
    assert!(!dir.join("missing").exists());
    Ok(())
}

#[test]
fn doctor_flags_missing_fts5_on_wal_database() -> Result<()> {
    let home = tempfile::tempdir()?;
    let file = state(&home)?.join("state.db");
    hub_store::rusqlite::Connection::open(&file)?
        .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE records(id INTEGER);")?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    let v = doctor(&mut hub(&home), 1)?;
    assert_eq!(check(&v, "permissions")["status"], "ok");
    assert_eq!(check(&v, "sqlite")["status"], "error");
    Ok(())
}

#[test]
fn doctor_distinguishes_msb_discovery_and_invalid_policy() -> Result<()> {
    let home = tempfile::tempdir()?;
    let tool = home.path().join("msb");
    let missing = doctor(hub(&home).env("MEMCAGE_MSB", &tool), 0)?;
    assert_eq!(check(&missing, "memcage.msb")["status"], "warning");
    fs::write(&tool, "#!/bin/sh\necho called > invoked\n")?;
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700))?;
    let present = doctor(hub(&home).env("MEMCAGE_MSB", &tool), 0)?;
    assert_eq!(check(&present, "memcage.msb")["status"], "ok");
    assert!(!home.path().join("invoked").exists());
    let invalid = doctor(
        hub(&home).env("AGENTHUB_CONFIG_HARNESS_NETWORK", "bogus"),
        1,
    )?;
    assert_eq!(check(&invalid, "config")["status"], "error");
    Ok(())
}

#[test]
fn private_launch_agent_is_only_a_snippet() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path().canonicalize()?;
    let dir = root.join("preview");
    let result = hub(&home)
        .env("HOME", root.join("a & b"))
        .args(["init", "--write"])
        .arg(&dir)
        .output()?;
    assert!(result.status.success(), "{result:?}");
    let file = dir.join("agenthub.launchd.plist");
    let xml = fs::read_to_string(&file)?;
    for piece in [
        "a &amp; b/.local/bin",
        "<string>daemon</string>",
        "<string>--quiet</string>",
        "<key>ThrottleInterval</key>",
        "<key>RunAtLoad</key><true/>",
        "<key>KeepAlive</key><true/>",
        "<string>Background</string>",
        "<array><string>/",
    ] {
        assert!(xml.contains(piece), "{piece}");
    }
    assert!(!xml.contains("StandardOutPath") && !xml.contains("StandardErrorPath"));
    assert!(!root.join("Library").exists());
    #[cfg(target_os = "macos")]
    assert!(
        Command::new("/usr/bin/plutil")
            .arg("-lint")
            .arg(&file)
            .status()?
            .success()
    );
    Ok(())
}

#[test]
fn quiet_daemon_discards_diagnostics_without_creating_logs() -> Result<()> {
    let home = tempfile::tempdir()?;
    let path = home.path().join(".claude/projects/demo");
    fs::create_dir_all(&path)?;
    fs::write(path.join("bad.jsonl"), "invalid\n".repeat(100))?;
    let result = hub(&home).args(["daemon", "--quiet", "--once"]).output()?;
    assert!(result.status.success(), "{result:?}");
    assert!(result.stdout.is_empty() && result.stderr.is_empty());
    let db = hub_store::Store::open(&home.path().join("state"))?;
    assert_eq!(
        db.db
            .query_row("SELECT count(*) FROM corruptions", [], |r| r
                .get::<_, i64>(0))?,
        100
    );
    Ok(())
}
