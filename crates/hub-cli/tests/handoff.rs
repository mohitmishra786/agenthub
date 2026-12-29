//! `ah handoff` on the logs of a harness, from the archive to the reader.
mod common;
use anyhow::Result;
use common::Home;
use serde_json::{Value, json};
use std::{fs, path::PathBuf, process::Command};

const SECRET: &str =
    "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ-abcdefgAA";

fn run(cmd: &mut Command) -> Result<String> {
    let out = cmd.output()?;
    let error = String::from_utf8_lossy(&out.stderr);
    anyhow::ensure!(out.status.success(), "{cmd:?}: {error}");
    Ok(String::from_utf8(out.stdout)?)
}
/// A closed session of Claude in the work folder.
fn session(h: &Home) -> Result<()> {
    let work = h.path.join("work");
    for args in [&["init", "-q", "-b", "topic"][..], &["add", "."]] {
        run(Command::new("git").args(args).current_dir(&work))?;
    }
    let mut n = 0;
    let mut row = |kind: &str, content: Value| {
        n += 1;
        json!({"type":kind, "uuid":format!("u{n}"), "sessionId":"0f3a5c1e-aaaa-4bbb-8ccc-123456789012", "cwd":work,
            "timestamp":format!("2026-12-29T10:00:{n:02}.000Z"),
            "sourceToolAssistantUUID":format!("u{}", n - 1),
            "message":{"role":kind, "content":content}})
        .to_string()
    };
    let rows = [
        row(
            "user",
            json!(format!("Make the parser faster, the key is {SECRET}")),
        ),
        row(
            "assistant",
            json!([{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test speed"}}]),
        ),
        row(
            "user",
            json!([{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":format!("Exit code 101\nerror: too slow {SECRET}")}]),
        ),
        row(
            "assistant",
            json!([{"type":"text","text":"The table lookup is the slow part."}]),
        ),
    ];
    let logs = h.path.join(".claude/projects/work");
    fs::create_dir_all(&logs)?;
    fs::write(
        logs.join("0f3a5c1e-aaaa-4bbb-8ccc-123456789012.jsonl"),
        rows.join("\n") + "\n",
    )?;
    run(&mut h.ah(&["daemon", "--once"]))?;
    Ok(())
}
#[test]
fn a_closed_session_becomes_a_handoff() -> Result<()> {
    let h = Home::new()?;
    // Other tests may slow Git down.
    h.config("[handoff]\ngit_ms = 10000\n")?;
    session(&h)?;
    let text = run(&mut h.ah(&["handoff", "--stdout"]))?;
    for part in [
        "# Handoff: work",
        "Make the parser faster",
        "1. `cargo test speed` failed in turn 1, exit code 101",
        "too slow",
        "slow part",
        "branch `topic`",
    ] {
        assert!(text.contains(part), "{part}\n{text}");
    }
    assert!(!text.contains("sk-ant"), "{text}");
    assert_eq!(
        run(&mut h.ah(&["handoff", "--stdout", "--last", "claude"]))?,
        text
    );
    assert!(run(&mut h.ah(&["handoff", "--list"]))?.contains("Make the parser faster"));
    // The evidence can be read by the ID in the packet.
    let at = text.find("read-blob`: `").expect("evidence") + 13;
    let blob = run(&mut h.ah(&["read-blob", &text[at..at + 12]]))?;
    assert!(blob.contains("too slow") && !blob.contains("sk-ant"));
    // To the clipboard, which is a file here.
    let clipboard = h.path.join("clipboard");
    h.tool("clip", &format!("exec cat > '{}'", clipboard.display()))?;
    run(h
        .ah(&["handoff", "--copy"])
        .env("AGENTHUB_CLIPBOARD", h.path.join("bin/clip")))?;
    assert_eq!(fs::read_to_string(clipboard)?, text);
    // Two at once keep both files.
    let both: Vec<_> = (0..2)
        .map(|_| {
            h.ah(&["handoff", "--file"])
                .stdout(std::process::Stdio::piped())
                .spawn()
        })
        .collect::<std::io::Result<_>>()?;
    let mut paths = vec![];
    for child in both {
        let out = child.wait_with_output()?;
        paths.push(PathBuf::from(String::from_utf8(out.stdout)?.trim()));
    }
    assert_ne!(paths[0], paths[1]);
    let index = fs::read_to_string(paths[0].with_file_name("INDEX.md"))?;
    for path in &paths {
        assert_eq!(fs::read_to_string(path)?, text);
        assert!(index.contains(path.file_name().unwrap().to_str().unwrap()));
    }
    // An agent that starts from it reads the packet through the hub.
    h.tool("codex", "for last; do :; done\necho \"$last\"")?;
    let said = run(&mut h.ah(&["handoff", "--to", "codex"]))?;
    let id = said
        .split_whitespace()
        .find(|w| w.len() == 64)
        .expect("an ID");
    let c = hub_capsule::read(&h.state()?, id)?;
    assert!(c.packet.unwrap().contains("too slow"));
    Ok(())
}
#[test]
fn a_goal_alone_makes_a_capsule() -> Result<()> {
    let h = Home::new()?;
    let id = run(&mut h.ah(&["handoff", "finish the parser", "--session", "manual"]))?;
    assert_eq!(
        hub_capsule::read(&h.state()?, id.trim())?.goal,
        "finish the parser"
    );
    let out = h.ah(&["handoff"]).output()?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no session of this project"));
    Ok(())
}

/// Reads the digest like a small model, and answers in the format of its harness.
fn model(h: &Home, name: &str, format: &str) -> Result<()> {
    let script = r####"
input=$(cat)
case "$input" in *"GOAL: Make the parser faster"*"FAILED AND NEVER"*) seen=whole;; *) seen=nothing;; esac
case "$input" in *sk-ant*) seen=secret;; esac
text="## State\\nRead by $(basename "$0"), $seen, marker ${AGENTHUB_CHECKPOINT:-none}, relay ${AGENTHUB_RELAY:-none}, folder $(ls >/dev/null 2>&1 && echo open) with $(ls | wc -l | tr -d ' ') files.\\n\\n## Decisions\\nThe table lookup stays, options $(echo "$@" | tr -d '\"\n')"
printf 'FORMAT\n' "$text"
"####;
    h.tool(name, &script.replace("FORMAT", format))
}
const CLAUDE: &str = r#"{"type":"result","is_error":false,"result":"%s"}"#;

#[test]
fn every_harness_can_summarize_its_sessions() -> Result<()> {
    let h = Home::new()?;
    h.config("[handoff]\ngit_ms = 10000\n")?;
    session(&h)?;
    model(&h, "claude", CLAUDE)?;
    model(
        &h,
        "codex",
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"%s"}}"#,
    )?;
    model(&h, "opencode", r#"{"type":"text","part":{"text":"%s"}}"#)?;
    model(
        &h,
        "agy",
        r#"{"event":"init"}\n{"event":"result","result":{"status":"SUCCESS","response":"%s"}}"#,
    )?;
    let store = h.state()?;
    for (origin, program, model, options) in [
        (
            "claude",
            "claude",
            "claude-haiku-5-5",
            "--safe-mode --tools  --strict-mcp-config --no-session-persistence",
        ),
        (
            "codex",
            "codex",
            "gpt-6-luna",
            "exec --ephemeral --ignore-user-config",
        ),
        (
            "opencode",
            "opencode",
            "opencode/deepseek-v4.1-flash-free",
            "run --standalone --archived",
        ),
        (
            "gemini",
            "agy",
            "gemini-helium-low",
            "--no-server --disable-slash-commands",
        ),
    ] {
        // The same work, as if this harness had done it.
        store.db.execute_batch(&format!(
            "DELETE FROM summaries; UPDATE signal_sessions SET origin='{origin}'"
        ))?;
        let out = h.ah(&["handoff", "--stdout", "--summarize"]).output()?;
        let (text, said) = common::text(&out);
        assert!(said.contains(&format!("{model} read about")), "{said}");
        for part in [
            format!("(by {model})"),
            format!("Read by {program}, whole, marker 1, relay none, folder open with 0 files."),
            options.into(),
            "`cargo test speed` failed".into(),
        ] {
            assert!(text.contains(&part), "{origin}: {part}\n{text}");
        }
        let out = h.ah(&["handoff", "--stdout", "--summarize"]).output()?;
        assert!(common::text(&out).1.contains("still up to date"));
    }
    Ok(())
}
#[test]
fn a_model_that_fails_changes_nothing() -> Result<()> {
    let h = Home::new()?;
    let config = "[handoff]\ngit_ms = 10000\ntimeout_secs = 5\n";
    h.config(config)?;
    session(&h)?;
    let plain = run(&mut h.ah(&["handoff", "--stdout"]))?;
    let summarize = |why: &str| -> Result<()> {
        let start = std::time::Instant::now();
        let out = h.ah(&["handoff", "--stdout", "--summarize"]).output()?;
        let (text, said) = common::text(&out);
        assert!(out.status.success() && said.contains(why), "{said}");
        assert_eq!(text, plain.trim());
        assert!(start.elapsed().as_secs() < 15);
        Ok(())
    };
    h.tool("claude", "exec sleep 60")?;
    summarize("claude-haiku-5-5 did not answer within 5 s. The handoff is complete")?;
    h.tool("claude", "echo no; exit 3")?;
    summarize("claude-haiku-5-5 wrote no summary")?;
    // Neither a question nor a refusal is a summary.
    h.tool("claude", r#"cat >/dev/null; echo '{"type":"result","is_error":false,"result":"I did not receive any text on standard input. Please paste the text or the instructions that you would like me to follow."}'"#)?;
    summarize("claude-haiku-5-5 did not answer in the format of a summary")?;
    // Another program can do it, too.
    h.config(&format!(
        "{config}[handoff.summarizer.claude]\ncommand = [\"/bin/sh\", \"-c\", \"exit 4\"]\n"
    ))?;
    summarize("/bin/sh wrote no summary")?;
    h.config(config)?;
    h.tool("claude", r#"cat >/dev/null; echo '{"type":"result","is_error":true,"result":"You have hit your 5-hour limit"}'; exit 1"#)?;
    summarize("hit your 5-hour limit")?;
    // Nobody asks a model that has nothing left, also if it would answer.
    model(&h, "claude", CLAUDE)?;
    summarize("no model was asked")?;
    Ok(())
}
