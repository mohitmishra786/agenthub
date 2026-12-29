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
