//! Runs `ah` with stand-ins for the vendors' programs, inside the real sandbox.
#![cfg(target_os = "macos")]
mod common;
use anyhow::{Result, ensure};
use common::{Home, text};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Command, Stdio},
};

/// Whether any file below `dir` contains this text.
fn contains(dir: &Path, needle: &str) -> Result<bool> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = path.symlink_metadata()?;
        if meta.is_dir() && contains(&path, needle)?
            || meta.is_file()
                && fs::read(&path)?
                    .windows(needle.len())
                    .any(|w| w == needle.as_bytes())
        {
            return Ok(true);
        }
    }
    Ok(false)
}
const REPORT: &str = r#"
for name in ANTHROPIC_API_KEY ANTHROPIC_BASE_URL OPENAI_API_KEY GEMINI_API_KEY GOOGLE_API_KEY OPENCODE_API_KEY CLAUDE_CODE_USE_BEDROCK WORK_KEY MY_KEY; do
    eval "test -z \"\${$name:-}\" || echo $name"
done
echo "$OTEL_RESOURCE_ATTRIBUTES"
"#;

#[test]
fn accounts_are_kept_apart() -> Result<()> {
    let h = Home::new()?;
    h.config(
        "[auth.profiles.work]\nkey_env = \"WORK_KEY\"\n[auth.profiles.mock]\nkey_env = \"WORK_KEY\"\ninject_as = \"MY_KEY\"\n\
         [harnesses.mock-api]\ncommand = [\"mock\"]\nauth = \"mock\"\n",
    )?;
    let names = ["claude", "codex", "opencode", "gemini"];
    for name in names.iter().chain(&["mock"]) {
        h.tool(name, REPORT)?;
    }
    let run = |args: &[&str]| -> Result<Vec<String>> {
        let out = h
            .ah(args)
            .env("ANTHROPIC_API_KEY", "sk-ant-dummy-1")
            .env("OPENAI_API_KEY", "sk-dummy-1")
            .env("GEMINI_API_KEY", "gm-dummy-1")
            .env("OPENCODE_API_KEY", "oc-dummy-1")
            .env("CLAUDE_CODE_USE_BEDROCK", "1")
            .env("WORK_KEY", "sk-dummy-work")
            .output()?;
        let (stdout, stderr) = text(&out);
        ensure!(out.status.success(), "{stderr}");
        assert!(!format!("{stdout}{stderr}").contains("dummy"), "{stderr}");
        Ok(stdout.lines().map(String::from).collect())
    };
    for name in names {
        assert_eq!(run(&[name])?, ["agenthub.auth_mode=subscription"], "{name}");
    }
    for (name, variable) in names.iter().zip([
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "OPENCODE_API_KEY",
        "GEMINI_API_KEY",
    ]) {
        assert_eq!(
            run(&[name, "--auth", "api"])?,
            [variable, "agenthub.auth_mode=api_key"]
        );
        assert_eq!(
            run(&["--profile", "work", name])?,
            [variable, "agenthub.auth_mode=api_key,agenthub.profile=work"]
        );
    }
    let mock = ["MY_KEY", "agenthub.auth_mode=api_key,agenthub.profile=mock"];
    assert_eq!(run(&["mock-api", "--auth", "api"])?, mock);
    assert_eq!(run(&["mock-api"])?, mock);
    assert!(!contains(&h.path.join("state"), "dummy")?);
    assert!(!contains(&h.path.join("runtime"), "dummy")?);

    let out = h.ah(&["claude", "--auth", "api"]).output()?;
    let error = text(&out).1;
    assert!(error.contains("ANTHROPIC_API_KEY is not set"), "{error}");
    let out = h.ah(&["claude", "--max-budget-usd", "1"]).output()?;
    let error = text(&out).1;
    assert!(
        !out.status.success() && error.contains("one-shot"),
        "{error}"
    );
    let out = h.ah(&["nobody"]).output()?;
    assert!(text(&out).1.contains("unknown harness `nobody`"));
    Ok(())
}
#[test]
fn accounts_are_reported_without_secrets() -> Result<()> {
    let h = Home::new()?;
    h.config("[auth.profiles.work]\nkey_env = \"WORK_KEY\"\n[auth.default]\ngemini = \"work\"\n")?;
    h.tool(
        "claude",
        r#"echo '{"loggedIn":true,"authMethod":"claude.ai","email":"private@example.org"}'"#,
    )?;
    h.tool("codex", "echo Logged in using ChatGPT")?;
    fs::create_dir(h.path.join(".claude"))?;
    fs::write(
        h.path.join(".claude/settings.json"),
        r#"{"apiKeyHelper":"echo dummy-helper"}"#,
    )?;
    fs::write(h.path.join("work/.env"), "OPENAI_API_KEY=sk-dummy\n")?;
    for args in [&["auth", "status"][..], &["auth", "status", "--json"]] {
        let out = h.ah(args).env("WORK_KEY", "sk-dummy").output()?;
        let (stdout, stderr) = text(&out);
        ensure!(out.status.success(), "{stderr}");
        for word in ["apiKeyHelper", "OPENAI_API_KEY", "ChatGPT", "WORK_KEY"] {
            assert!(stdout.contains(word), "{word} {stdout}");
        }
        assert!(!stdout.contains("dummy") && !stdout.contains("private@"));
    }
    let out = h.ah(&["doctor", "--json"]).output()?;
    let report: Value = serde_json::from_slice(&out.stdout)?;
    let status = |name: &str| {
        let checks = report["checks"].as_array().unwrap();
        checks.iter().find(|c| c["name"] == name).unwrap()["status"].clone()
    };
    assert_eq!(status("auth.claude"), "warning");
    assert_eq!(status("auth.gemini"), "ok");
    assert!(!text(&out).0.contains("dummy"));
    let out = h.ah(&["claude"]).output()?;
    assert!(
        text(&out)
            .1
            .contains("warning: claude may not use your subscription")
    );
    Ok(())
}
#[test]
fn the_sandbox_is_small_and_explains_itself() -> Result<()> {
    let h = Home::new()?;
    for dir in [".ssh", "other", "extra", ".claude", "Library/Keychains"] {
        fs::create_dir_all(h.path.join(dir))?;
        fs::write(h.path.join(dir).join("file"), "content")?;
    }
    h.tool(
        "claude",
        r#"
for file in .ssh/file other/file Library/Keychains/file state/state.db runtime/leases.db; do
    cat "$HOME/$file" >/dev/null 2>&1 && echo "read $file"
done
touch "$HOME/new" 2>/dev/null && echo "wrote home"
set -e
echo x > file; echo x > "$HOME/.claude/file"; echo x > "$HOME/.claude.json"; mkdir "$HOME/.claude.json.lock"
echo ok
"#,
    )?;
    let out = h.ah(&["claude"]).output()?;
    let (stdout, stderr) = text(&out);
    assert_eq!(stdout, "ok", "{stderr}");

    h.tool(
        "codex",
        "cat \"$HOME/other/file\" && echo x > \"$HOME/extra/file\"",
    )?;
    let out = h.ah(&["codex"]).output()?;
    let error = text(&out).1;
    assert_eq!(out.status.code(), Some(1));
    // The system log can be unavailable, so only a report is checked.
    if error.contains("the sandbox denied") {
        assert!(
            error.contains("other/file. Allow it with --allow-read"),
            "{error}"
        );
    } else {
        eprintln!("no denial in the system log: {error}");
    }
    let (read, write) = (h.path.join("other"), h.path.join("extra"));
    let (read, write) = (read.to_str().unwrap(), write.to_str().unwrap());
    let args = ["codex", "--allow-read", read, "--add-dir", write];
    let out = h.ah(&args).output()?;
    ensure!(out.status.success(), "{out:?}");
    ensure!(h.ah(&["codex", "--no-sandbox"]).status()?.success());

    for dir in [h.path.clone(), h.path.parent().unwrap().into()] {
        let out = h.ah(&["claude"]).current_dir(dir).output()?;
        let error = text(&out).1;
        assert!(error.contains("whole home directory"), "{error}");
    }
    let out = h.ah(&["gemini"]).output()?;
    assert!(text(&out).1.contains("`gemini` is not installed"));
    Ok(())
}
#[test]
fn network_denial_covers_sockets_and_tools() -> Result<()> {
    let h = Home::new()?;
    let server = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = server.local_addr()?.port();
    let socket = h.path.join("service");
    let _listener = std::os::unix::net::UnixListener::bind(&socket)?;
    h.tool(
        "codex",
        &format!(
            "nc -z -w 2 127.0.0.1 {port} 2>/dev/null && echo tcp\nnc -zU \"$HOME/service\" 2>/dev/null && echo socket\nexit 0"
        ),
    )?;
    let out = h.ah(&["codex"]).output()?;
    assert_eq!(text(&out).0, "tcp");
    let out = h.ah(&["codex", "--net", "deny"]).output()?;
    assert_eq!(text(&out).0, "");
    Ok(())
}
#[test]
fn the_allowlist_is_the_only_way_out() -> Result<()> {
    let h = Home::new()?;
    let (listed, other) = (
        std::net::TcpListener::bind("127.0.0.1:0")?,
        std::net::TcpListener::bind("127.0.0.1:0")?,
    );
    let (open, closed) = (listed.local_addr()?.port(), other.local_addr()?.port());
    let call = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"web_fetch","arguments":{"url":"https://192.0.2.7/x"}}});
    let page = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ui_inspect","arguments":{"url":format!("http://127.0.0.1:{closed}/")}}});
    h.tool("client", CLIENT)?;
    h.tool(
        "codex",
        &format!(
            "case \"$HTTPS_PROXY\" in http://ah:*@127.0.0.1:*) echo proxy;; esac\n\
             curl -sS -m 5 https://blocked.example/ 2>&1 | grep -o 'response 403'\n\
             curl -s -m 5 http://blocked.example/ | grep -o 'sandbox allow --host blocked.example'\n\
             curl -s -m 5 --noproxy '*' http://127.0.0.1:{closed}/ || echo direct $?\n\
             curl -s -m 5 --noproxy '*' http://192.0.2.7/ || echo direct $?\n\
             nc -z -w 2 127.0.0.1 {open} 2>/dev/null && echo open\n\
             nc -z -w 2 127.0.0.1 {closed} 2>/dev/null && echo closed\n\
             nslookup -timeout=1 -retry=0 example.org 8.8.8.8 >/dev/null 2>&1 && echo dns\n\
             client '{call}'\nclient '{page}'\nexit 0"
        ),
    )?;
    let out = h
        .ah(&["codex", "--net", "allowlist"])
        .env(
            "AGENTHUB_CONFIG_ALLOW_HOSTS",
            format!("[\"localhost:{open}\"]"),
        )
        .output()?;
    let (stdout, stderr) = text(&out);
    let plain: Vec<_> = stdout.lines().filter(|l| !l.starts_with('{')).collect();
    assert_eq!(
        plain,
        [
            "proxy",
            "response 403",
            "sandbox allow --host blocked.example",
            "direct 7",
            "direct 7",
            "open"
        ],
        "{stdout} {stderr}"
    );
    let replies = answers(&stdout);
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 11);
    for reply in [&replies[2], &replies[5]] {
        assert!(
            reply.to_string().contains("not among the allowed hosts"),
            "{stdout}"
        );
    }
    assert!(
        stderr.contains("refused blocked.example:443, blocked.example:80"),
        "{stderr}"
    );
    let out = h.ah(&["sandbox", "status", "codex"]).output()?;
    let (stdout, _) = text(&out);
    assert!(
        stdout.contains("network   allow") && stdout.contains("blocked.example:443 (not in"),
        "{stdout}"
    );
    // A guest and an unconfined agent cannot have it.
    for other in [["--no-sandbox", "codex"], ["--sandbox=image", "codex"]] {
        let mut args = vec!["--net", "allowlist"];
        args.extend(other);
        assert!(!h.ah(&args).output()?.status.success());
    }
    Ok(())
}
#[test]
fn a_path_is_opened_after_a_look_at_the_change() -> Result<()> {
    let h = Home::new()?;
    let data = h.path.join("data");
    fs::create_dir(&data)?;
    fs::create_dir(h.path.join(".ssh"))?;
    fs::write(data.join("a"), "hello")?;
    h.tool("codex", "cat \"$HOME/data/a\" 2>/dev/null\nexit 0")?;
    let run = || -> Result<String> { Ok(text(&h.ah(&["codex"]).output()?).0) };
    assert_eq!(run()?, "");
    let allow = |args: &[&str]| -> Result<(bool, String)> {
        let out = h
            .ah(&["sandbox", "allow"])
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        let (stdout, stderr) = text(&out);
        Ok((out.status.success(), stdout + &stderr))
    };
    let path = data.to_str().unwrap();
    let (done, shown) = allow(&[path])?;
    assert!(
        !done && shown.contains("+harness_read = [") && shown.contains("--yes"),
        "{shown}"
    );
    assert_eq!(run()?, "");
    assert!(allow(&[path, "--yes"])?.0);
    assert_eq!(run()?, "hello");
    assert!(allow(&[path])?.1.contains("already"));
    assert!(allow(&["--host", "*.example.org", "--yes"])?.0);
    let ssh = h.path.join(".ssh");
    for bad in [
        &[ssh.to_str().unwrap(), "--yes"][..],
        &[h.path.to_str().unwrap(), "--yes"],
        &["--host", "https://a.org", "--yes"],
        &["--host", "*", "--yes"],
    ] {
        assert!(!allow(bad)?.0, "{bad:?}");
    }
    let out = h.ah(&["sandbox", "status", "claude", "--json"]).output()?;
    let v: Value = serde_json::from_slice(&out.stdout)?;
    let read = v["agents"][0]["read"].to_string();
    assert!(read.contains("/data") && v["agents"].as_array().unwrap().len() == 1);
    Ok(())
}
/// A program that calls tools of the hub from inside an agent.
const CLIENT: &str = r#"
{
echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}'
echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
echo '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
echo "$1"
sleep ${2:-1}
} | "$HUB" mcp
"#;
fn answers(output: &str) -> Vec<Value> {
    output
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}
#[test]
fn agents_reach_the_hub_only_through_the_relay() -> Result<()> {
    let h = Home::new()?;
    h.tool("client", CLIENT)?;
    let call = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"capsule_write","arguments":{"capsule":{"goal":"nested","vcs_diff":"","last_test_error":null,"dead_ends":[],"blob_refs":[]}}}});
    h.tool(
        "claude",
        &format!(
            "echo '{{\"session_id\":\"s1\",\"tool_name\":\"Edit\",\"summary\":\"from a hook\"}}' | \"$HUB\" hook PostToolUse || exit 9\n\"$HUB\" hook SessionStart\nclient '{call}'\n\"$HUB\" claude 2>&1"
        ),
    )?;
    for net in ["allow", "deny"] {
        let out = h.ah(&["claude", "--net", net]).output()?;
        let (stdout, stderr) = text(&out);
        assert!(stdout.contains("from a hook"), "{net}: {stdout} {stderr}");
        let replies = answers(&stdout);
        assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 11);
        assert_eq!(replies[2]["result"]["isError"], false, "{stdout}");
        assert!(stdout.contains("delegate tool"), "{stdout}");
    }
    let capsules: i64 = h
        .state()?
        .db
        .query_row("SELECT count(*) FROM capsules", [], |r| r.get(0))?;
    assert_eq!(capsules, 1);
    // Nothing stays behind, and a wrong token gets no answer.
    let left = |pid: u32| {
        let own = fs::read_dir("/private/tmp").unwrap().flatten().find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(&format!("ah-{pid}-"))
        });
        own.is_some_and(|e| {
            assert_eq!(e.metadata().unwrap().permissions().mode() & 0o777, 0o700);
            true
        })
    };
    h.tool("codex", "echo \"$AGENTHUB_RELAY\"; sleep 3")?;
    let mut child = h.ah(&["codex"]).stdout(Stdio::piped()).spawn()?;
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line)?;
    assert!(left(child.id()));
    let (_, path) = line.trim().split_once('@').unwrap();
    let out = h
        .ah(&["hook", "SessionStart"])
        .env("AGENTHUB_RELAY", format!("wrong@{path}"))
        .output()?;
    assert!(!out.status.success() && out.stdout.is_empty());
    child.wait()?;
    assert!(!left(child.id()));
    Ok(())
}
#[test]
fn delegation_ends_at_the_first_level() -> Result<()> {
    let h = Home::new()?;
    let store = h.state()?;
    let id = hub_capsule::snapshot(&store, &h.path.join("work"), "p", "review", true)?;
    let call = |harness: &str| json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"delegate","arguments":{"harness":harness,"mode":"implement","capsule_id":id}}});
    h.tool("client", CLIENT)?;
    h.tool(
        "claude",
        &format!(
            "echo child-ran >> ran\nreason=$(client '{}' | grep -o 'may not delegate further')\nprintf '{{\"type\":\"result\",\"result\":\"%s\"}}' \"$reason\"",
            call("codex")
        ),
    )?;
    h.tool("codex", &format!("client '{}' 6", call("claude")))?;
    let out = h.ah(&["codex"]).output()?;
    let (stdout, stderr) = text(&out);
    let replies = answers(&stdout);
    let answer = replies
        .iter()
        .find(|r| r["id"] == 3)
        .unwrap_or_else(|| panic!("{stdout} {stderr}"));
    let report = answer["result"]["content"][0]["text"].as_str().unwrap();
    assert!(report.contains("may not delegate further"), "{report}");
    assert_eq!(
        fs::read_to_string(h.path.join("work/ran"))?.trim(),
        "child-ran"
    );
    Ok(())
}
#[test]
fn agents_share_the_machine() -> Result<()> {
    let h = Home::new()?;
    h.config("max_agents = 2\n")?;
    h.tool("codex", "echo ready; read -r line; echo \"$line\"")?;
    let mut children = vec![];
    for _ in 0..2 {
        let mut child = h
            .ah(&["codex"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        out.read_line(&mut line)?;
        assert_eq!(line.trim(), "ready");
        children.push((child, out));
    }
    let out = h.ah(&["codex"]).output()?;
    let error = text(&out).1;
    assert!(error.contains("2 agents are running already"), "{error}");
    for (mut child, mut out) in children {
        writeln!(child.stdin.take().unwrap(), "hello")?;
        let mut line = String::new();
        out.read_line(&mut line)?;
        assert_eq!(line.trim(), "hello");
        assert!(child.wait()?.success());
    }
    h.tool("codex", "exit 7")?;
    assert_eq!(h.ah(&["codex"]).output()?.status.code(), Some(7));
    drop(h.dir);
    Ok(())
}
#[test]
fn telemetry_names_the_account_and_memory_of_a_run() -> Result<()> {
    let h = Home::new()?;
    h.config("[auth.profiles.work]\nkey_env = \"WORK_KEY\"\n")?;
    // One session is known from a hook, and one only from its log.
    let time = "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)";
    let row = |id: &str, dir: &str| {
        format!(
            "{{\\\"sessionId\\\":\\\"{id}\\\",\\\"timestamp\\\":\\\"{time}\\\",\\\"cwd\\\":\\\"$PWD\\\",{dir}}}"
        )
    };
    let usage = "\\\"message\\\":{\\\"id\\\":\\\"m1\\\",\\\"model\\\":\\\"model-a\\\",\\\"usage\\\":{\\\"input_tokens\\\":3}},\\\"type\\\":\\\"assistant\\\"";
    let head = "\\\"directories\\\":[\\\"$PWD\\\"]";
    let message = "\\\"id\\\":\\\"g1\\\",\\\"type\\\":\\\"gemini\\\",\\\"model\\\":\\\"model-d\\\",\\\"tokens\\\":{\\\"input\\\":5}";
    h.tool(
        "claude",
        &format!(
            "echo '{{\"session_id\":\"s1\",\"tool_name\":\"Edit\"}}' | \"$HUB\" hook PostToolUse || exit 9\n\
             mkdir -p ~/.claude/projects/p && echo \"{}\" > ~/.claude/projects/p/s1.jsonl\nsleep 2",
            row("s1", usage)
        ),
    )?;
    h.tool(
        "gemini",
        &format!(
            "mkdir -p ~/.gemini/tmp/p/chats\nsleep 1\n(echo \"{}\"; echo \"{}\") > ~/.gemini/tmp/p/chats/session-1.jsonl\nexit 3",
            row("g1", head),
            row("g1", message)
        ),
    )?;
    for name in [".claude", ".gemini"] {
        fs::create_dir_all(h.path.join(name))?;
    }
    for (name, code) in [("claude", 0), ("gemini", 3)] {
        let out = h
            .ah(&["--profile", "work", name])
            .env("WORK_KEY", "sk-ant-dummy-key-for-tests")
            .output()?;
        assert_eq!(out.status.code(), Some(code), "{:?}", text(&out));
    }
    let out = h.ah(&["daemon", "--once"]).output()?;
    ensure!(out.status.success(), "{:?}", text(&out));
    let out = h.ah(&["telemetry", "--json", "--auth", "api"]).output()?;
    let v: Value = serde_json::from_slice(&out.stdout)?;
    for list in ["models", "memory"] {
        let mut found: Vec<_> = v[list]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let text = |k: &str| r[k].as_str().unwrap_or_default().to_owned();
                [text("harness"), text("auth_mode"), text("profile")]
            })
            .collect();
        found.sort();
        let expected =
            ["claude", "gemini"].map(|n| [n.into(), "api_key".into(), "work".to_owned()]);
        assert_eq!(found, expected, "{list}: {v:#}");
    }
    let claude = &v["memory"][0];
    assert!(claude["peak_mb"].as_i64().unwrap() >= 1, "{claude}");
    assert_eq!(
        (&claude["limit_mb"], &claude["running"]),
        (&json!(3072), &json!(0))
    );
    assert_eq!(v["memory"][1]["failed_exits"], 1);
    Ok(())
}
/// Ends programs that a failed test leaves behind.
struct Cleanup(Vec<u32>);
impl Drop for Cleanup {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = Command::new("/bin/kill")
                .arg(pid.to_string())
                .stderr(Stdio::null())
                .status();
        }
    }
}
/// The daemon, three agents with hooks and tools, a separate tool server and
/// previews of the cleanup all use one store at the same time.
#[test]
fn many_programs_share_one_store() -> Result<()> {
    const ROUNDS: usize = 12;
    let h = Home::new()?;
    h.config("otlp_port = 0\n")?;
    drop(h.state()?);
    let agents = ["claude", "codex", "gemini"];
    let capsule = |goal: &str| {
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"capsule_write",
            "arguments":{"capsule":{"goal":goal,"vcs_diff":"","last_test_error":null,"dead_ends":[],"blob_refs":[]}}}})
    };
    let search = json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"search_sessions",
        "arguments":{"query":"needle","origin":"claude","limit":5}}});
    h.tool("client", CLIENT)?;
    // Every agent runs until the others have started too.
    let script = |name: &str, own: &str| {
        format!(
            "touch \"started-{own}\"\n\
             while [ \"$(ls started-* | wc -l)\" -lt 4 ]; do sleep 0.05; done\n\
             for i in $(seq {ROUNDS}); do\n\
             echo \"{{\\\"session_id\\\":\\\"{name}-$i\\\",\\\"tool_name\\\":\\\"Edit\\\"}}\" | \"$HUB\" hook PostToolUse || exit 9\n\
             \"$HUB\" hook SessionStart >/dev/null || exit 8\n\
             done\n\
             client '{}\n{search}' 1",
            capsule(name)
        )
    };
    for name in agents {
        h.tool(name, &script(name, name))?;
    }
    h.tool("outside", &script("outside", "outside"))?;
    let logs = h.path.join(".claude/projects/p");
    fs::create_dir_all(&logs)?;
    let mut daemon = h.ah(&["daemon"]).stderr(Stdio::piped()).spawn()?;
    let mut running = vec![];
    for name in agents {
        running.push(
            h.ah(&[name])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?,
        );
    }
    let mut outside = h.ah(&[]);
    outside
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(h.path.join("work"));
    let mut shell = Command::new(h.path.join("bin/outside"));
    for (key, value) in outside.get_envs() {
        shell.env(key, value.unwrap_or_default());
    }
    running.push(
        shell
            .current_dir(h.path.join("work"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let pids = running.iter().chain([&daemon]).map(|c| c.id());
    let mut cleanup = Cleanup(pids.collect());
    let mut log = fs::File::create(logs.join("s.jsonl"))?;
    let mut lines = 0;
    let mut previews = 0;
    let end = std::time::Instant::now() + std::time::Duration::from_secs(90);
    loop {
        let states = running
            .iter_mut()
            .map(|c| c.try_wait())
            .collect::<Result<Vec<_>, _>>()?;
        // The numbers of ended programs can belong to others now.
        let left = running.iter().zip(&states).filter(|(_, s)| s.is_none());
        let left = left.map(|(c, _)| c.id()).chain([daemon.id()]);
        cleanup.0 = left.collect();
        if states.iter().all(Option::is_some) {
            break;
        }
        // The others would wait for an agent that did not start.
        let failed = states.iter().flatten().any(|s| !s.success());
        if failed || std::time::Instant::now() > end {
            drop(cleanup);
            let outputs: Vec<_> = running
                .into_iter()
                .map(|c| c.wait_with_output().map(|o| text(&o).1))
                .collect();
            panic!("{states:?} {outputs:#?}");
        }
        for _ in 0..50 {
            lines += 1;
            writeln!(
                log,
                "{}",
                json!({"sessionId":"s","text":format!("needle {lines}")})
            )?;
        }
        let out = h.ah(&["gc", "--dry-run", "--days", "1"]).output()?;
        ensure!(out.status.success(), "{:?}", text(&out));
        previews += 1;
    }
    for child in running {
        let out = child.wait_with_output()?;
        let (stdout, stderr) = text(&out);
        ensure!(out.status.success(), "{stdout} {stderr}");
        assert!(!stderr.to_lowercase().contains("lock"), "{stderr}");
        let replies = answers(&stdout);
        assert_eq!(replies.len(), 4, "{stdout} {stderr}");
        for reply in &replies[2..] {
            assert_eq!(reply["result"]["isError"], false, "{reply}");
        }
    }
    assert!(previews > 2);
    let store = h.state()?;
    let count = |sql: &str| store.db.query_row(sql, [], |r| r.get::<_, i64>(0));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while count("SELECT count(*) FROM records WHERE origin='claude'")? < lines {
        if std::time::Instant::now() > deadline {
            drop(cleanup);
            let out = daemon.wait_with_output()?;
            let found = store.stats()?;
            panic!("{lines} records expected: {found:#} {:?}", text(&out));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    drop(cleanup);
    let mut errors = String::new();
    std::io::Read::read_to_string(daemon.stderr.as_mut().unwrap(), &mut errors)?;
    assert!(daemon.wait()?.success(), "{errors}");
    assert!(!errors.to_lowercase().contains("lock"), "{errors}");
    assert_eq!(count("SELECT count(*) FROM capsules")?, 4);
    assert_eq!(count("SELECT count(*) FROM cards")?, 4 * ROUNDS as i64);
    Ok(())
}

/// A home directory with skills that are shared through links, as people set them up.
fn with_skills(h: &Home) -> Result<()> {
    let skill = |path: &str| -> Result<()> {
        let dir = h.path.join(path);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("SKILL.md"), format!("skill {path}"))?;
        Ok(())
    };
    skill(".agents/skills/shared")?;
    skill("dotfiles/linked")?;
    skill("dotfiles/neighbour")?;
    for dir in [
        ".claude/skills",
        ".codex/skills",
        ".config/opencode/skills",
        ".gemini/skills",
        ".ssh",
        "Documents",
    ] {
        fs::create_dir_all(h.path.join(dir))?;
    }
    fs::write(h.path.join(".ssh/id"), "secret")?;
    fs::write(h.path.join("Documents/letter"), "private")?;
    symlink(
        "../../.agents/skills/shared",
        h.path.join(".claude/skills/shared"),
    )?;
    symlink(
        "../../dotfiles/linked",
        h.path.join(".claude/skills/linked"),
    )?;
    // Two links, as tools create them that install a skill for several agents.
    symlink(
        "../../../.claude/skills/linked",
        h.path.join(".config/opencode/skills/linked"),
    )?;
    symlink(
        "../../.claude/skills/linked",
        h.path.join(".gemini/skills/linked"),
    )?;
    symlink(
        "../../.claude/skills/linked",
        h.path.join(".codex/skills/linked"),
    )?;
    symlink("../../.ssh", h.path.join(".agents/skills/keys"))?;
    symlink("../..", h.path.join(".agents/skills/everything"))?;
    symlink("../../Documents", h.path.join(".agents/skills/letters"))?;
    symlink("../../gone", h.path.join(".agents/skills/gone"))?;
    // A project that somebody else wrote.
    skill("work/.agents/skills/local")?;
    symlink(
        "../../../dotfiles/neighbour",
        h.path.join("work/.agents/skills/outside"),
    )?;
    ensure!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(h.path.join("work"))
            .status()?
            .success()
    );
    Ok(())
}
#[test]
fn skills_are_shared_and_nobody_can_change_them() -> Result<()> {
    let h = Home::new()?;
    with_skills(&h)?;
    let names = [
        ("claude", ".claude/skills"),
        ("codex", ".codex/skills"),
        ("opencode", ".config/opencode/skills"),
        ("opencode", ".claude/skills"),
        ("gemini", ".gemini/skills"),
    ];
    for (name, own) in names {
        // OpenCode reads the skills of Claude Code and nothing else there.
        let settings = if name == "opencode" {
            ".config/opencode"
        } else {
            own.trim_end_matches("/skills")
        };
        h.tool(
            name,
            &format!(
                r#"
cat "$HOME/.agents/skills/shared/SKILL.md" "$HOME/{own}/linked/SKILL.md" .agents/skills/local/SKILL.md >/dev/null || echo "cannot read"
ls "$HOME/.agents/skills" >/dev/null || echo "cannot list"
exec 2>/dev/null
for file in .ssh/id Documents/letter dotfiles/neighbour/SKILL.md .agents/skills/letters/letter .agents/skills/everything/Documents/letter; do
    cat "$HOME/$file" >/dev/null && echo "read $file"
done
for dir in "$HOME/.agents/skills" "$HOME/.agent/skills" "$HOME/{own}" "$HOME/dotfiles/linked" .agents/skills .claude/skills; do
    mkdir -p "$dir/new" && echo "wrote $dir"
done
echo x >> "$HOME/{own}/linked/SKILL.md" && echo "changed the target"
rm "$HOME/{own}/linked" && echo "removed the link"
ln "$HOME/.agents/skills/shared/SKILL.md" ./hard && echo "made a hard link"
for dir in "$HOME/{own}" "$HOME/$(dirname {own})" .agents; do
    mv "$dir" ./moved && echo "moved $dir"
done
[ {name} = opencode ] && echo x > "$HOME/.claude/settings" && echo "wrote to Claude"
echo x > "$HOME/{settings}/settings" && echo done
"#
            ),
        )?;
        let out = h.ah(&[name]).output()?;
        let (stdout, stderr) = text(&out);
        assert_eq!(stdout, "done", "{name}: {stderr}");
        assert!(!stderr.contains("not permitted"), "{name}: {stderr}");
    }
    Ok(())
}
/// A project without skills must not get any from an agent, whatever way it takes.
#[test]
fn agents_cannot_add_skills_to_a_project() -> Result<()> {
    const WAYS: &str = r#"
exec 2>/dev/null
for d in .agents .claude .codex .gemini .opencode; do
    mkdir -p "up$d/skills/x" && echo x > "up$d/skills/x/SKILL.md"
    case "$way" in
    rename) mv "up$d" $d ;;
    link) ln -s "up$d" $d ;;
    away) mv $d "old$d"; mv "up$d" $d ;;
    case) mkdir -p "$(echo $d | tr a-z A-Z)/Skills/x" && echo x > "$(echo $d | tr a-z A-Z)/Skills/x/SKILL.md" ;;
    direct) mkdir -p $d/skills/x && echo x > $d/skills/x/SKILL.md ;;
    esac
    [ -e $d/skills/x/SKILL.md ] && echo "$d has a skill"
done
echo x > "$own/settings.local.json" || echo "no settings"
echo "$way done"
"#;
    for (name, own) in [
        ("claude", ".claude"),
        ("codex", ".codex"),
        ("opencode", ".opencode"),
        ("gemini", ".gemini"),
    ] {
        for existing in [false, true] {
            for way in ["direct", "rename", "link", "away", "case"] {
                let h = Home::new()?;
                h.tool(name, &format!("way={way}\nown={own}\n{WAYS}"))?;
                if existing {
                    for d in [".agents", ".claude", ".codex", ".gemini", ".opencode"] {
                        fs::create_dir(h.path.join("work").join(d))?;
                    }
                }
                let out = h.ah(&[name]).output()?;
                let (stdout, stderr) = text(&out);
                assert_eq!(stdout, format!("{way} done"), "{name} {existing}: {stderr}");
            }
        }
        // Without settings to save, nothing is left behind.
        let h = Home::new()?;
        h.tool(name, "ls -A; exit 0")?;
        let out = h.ah(&[name]).output()?;
        assert_eq!(text(&out).0, own);
        assert_eq!(fs::read_dir(h.path.join("work"))?.count(), 0);
    }
    Ok(())
}
#[test]
fn skills_are_listed_and_can_be_configured() -> Result<()> {
    let h = Home::new()?;
    with_skills(&h)?;
    fs::create_dir_all(h.path.join("team/skills/extra"))?;
    fs::write(h.path.join("team/skills/extra/SKILL.md"), "extra")?;
    h.config("[skills]\nread = [\"~/team/skills\"]\n")?;
    let out = h.ah(&["skills", "list", "--json"]).output()?;
    let v: Value = serde_json::from_slice(&out.stdout)?;
    let rows = v["skills"].as_array().unwrap();
    let find = |name: &str, folder: &str| {
        rows.iter()
            .find(|r| r["name"] == name && r["folder"].as_str().unwrap().ends_with(folder))
            .unwrap_or_else(|| panic!("no {name} in {folder}: {v}"))
    };
    let shared = find("shared", ".agents/skills");
    assert_eq!(
        shared["agents"],
        json!(["claude", "codex", "opencode", "gemini"])
    );
    assert_eq!(shared["state"], "ready");
    assert_eq!(find("extra", "team/skills")["state"], "ready");
    assert_eq!(
        find("linked", ".gemini/skills")["agents"],
        json!(["gemini"])
    );
    for (name, word) in [
        ("keys", "credentials"),
        ("everything", "home directory"),
        ("letters", "not a skill"),
    ] {
        let row = find(name, ".agents/skills");
        assert_eq!(row["state"], "refused", "{name}");
        assert!(row["reason"].as_str().unwrap().contains(word), "{row}");
    }
    assert_eq!(find("gone", ".agents/skills")["state"], "broken");
    assert!(
        find("outside", "work/.agents/skills")["reason"]
            .as_str()
            .unwrap()
            .contains("leads out of it")
    );
    let out = h.ah(&["skills", "list"]).output()?;
    assert!(text(&out).0.contains("keys -> ~/.ssh  refused:"));

    // Without sharing, the skills stay protected.
    h.config("[skills]\nenabled = false\n")?;
    h.tool(
        "claude",
        "cat \"$HOME/.agents/skills/shared/SKILL.md\" 2>/dev/null; mkdir \"$HOME/.claude/skills/new\" 2>/dev/null; exit 0",
    )?;
    assert_eq!(text(&h.ah(&["claude"]).output()?).0, "");
    assert!(!h.path.join(".claude/skills/new").exists());
    h.config("")?;

    // Working on a skill is a decision of the user.
    h.tool("claude", "echo x >> SKILL.md && echo changed")?;
    let dir = h.path.join(".agents/skills/shared");
    let out = h.ah(&["claude"]).current_dir(&dir).output()?;
    assert!(text(&out).1.contains("--no-sandbox"), "{out:?}");
    let out = h
        .ah(&["claude", "--no-sandbox"])
        .current_dir(&dir)
        .output()?;
    assert_eq!(text(&out).0, "changed");
    Ok(())
}
#[test]
fn local_mcp_servers_get_a_hint() -> Result<()> {
    let h = Home::new()?;
    fs::create_dir(h.path.join(".railway"))?;
    fs::write(
        h.path.join(".claude.json"),
        r#"{"mcpServers":{"railway":{"command":"railway","env":{"TOKEN":"dummy-secret"}},
            "search":{"type":"http","url":"https://dummy.example.org"}}}"#,
    )?;
    h.tool("railway", "exit 0")?;
    h.tool(
        "claude",
        "ls \"$HOME/.railway\" >/dev/null 2>&1 && echo open; exit 0",
    )?;
    let out = h.ah(&["claude"]).output()?;
    let (stdout, stderr) = text(&out);
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("the MCP server railway cannot read ~/.railway")
            && stderr.contains("--allow-read ~/.railway")
            && stderr.contains("harness_read = [\"~/.railway\"]"),
        "{stderr}"
    );
    let out = h.ah(&["doctor", "--json"]).output()?;
    let report = text(&out).0;
    assert!(report.contains("mcp.claude.railway") && report.contains("mcp.claude.search"));
    assert!(!format!("{report}{stderr}").contains("dummy"), "{report}");
    // The advice works.
    h.config("harness_read = [\"~/.railway\"]\n")?;
    let (stdout, stderr) = text(&h.ah(&["claude"]).output()?);
    assert_eq!(stdout, "open");
    assert!(!stderr.contains("railway"), "{stderr}");
    Ok(())
}
#[test]
fn antigravity_stands_in_for_gemini() -> Result<()> {
    let h = Home::new()?;
    h.tool("agy", "echo \"agy $*\"; echo x > \"$HOME/.gemini/file\"")?;
    fs::create_dir(h.path.join(".gemini"))?;
    for name in ["gemini", "antigravity"] {
        let (stdout, stderr) = text(&h.ah(&[name, "models"]).output()?);
        assert_eq!(stdout, "agy --no-server models", "{stderr}");
    }
    h.tool("gemini", "echo \"gemini $*\"")?;
    assert_eq!(text(&h.ah(&["gemini", "x"]).output()?).0, "gemini x");
    let out = h.ah(&["antigravity", "x"]).output()?;
    assert_eq!(text(&out).0, "agy --no-server x");
    Ok(())
}
