//! Cache a bounded SessionStart table of contents outside the CLI startup path.
use anyhow::{Context, Result};
use hub_redact::{clean, identity};
use hub_schema::{AgentTraceEdge, atomic_write, now};
use hub_store::{Store, rusqlite::params};
use serde_json::Value;
use std::path::Path;
pub const TOC_TOKENS: usize = 300;
/// Accept vendor spellings such as `SessionStart`, `session-start` and `AfterTool`.
pub fn canonical(event: &str) -> Option<&'static str> {
    let name: String = event
        .chars()
        .filter(|c| !matches!(c, '-' | '_'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match name.as_str() {
        "sessionstart" => Some("SessionStart"),
        "posttooluse" | "aftertool" => Some("PostToolUse"),
        "sessionend" => Some("SessionEnd"),
        _ => None,
    }
}
/// Read only a bounded, precomputed TOC, even during a cold start.
pub fn session_start(home: &Path) -> Result<String> {
    use std::io::Read;
    let path = home.join("toc.txt");
    let metadata = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e.into()),
    };
    anyhow::ensure!(metadata.is_file(), "invalid TOC file");
    let mut bytes = Vec::with_capacity(TOC_TOKENS * 4);
    std::fs::File::open(path)?
        .take((TOC_TOKENS * 4) as u64)
        .read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
pub fn handle(home: &Path, event: &str, v: &Value, root: &Path) -> Result<String> {
    let toc = home.join("toc.txt");
    let event = canonical(event).context("unknown lifecycle event")?;
    if event == "SessionStart" {
        return session_start(home);
    }
    let s = Store::open(home)?;
    hub_trace::init(&s)?;
    let id = identity(v["session_id"].as_str().context("session_id required")?);
    let file = v["file_path"]
        .as_str()
        .or_else(|| v.pointer("/tool_input/file_path")?.as_str())
        .unwrap_or("");
    let path = Path::new(file)
        .strip_prefix(root)
        .unwrap_or(Path::new(file))
        .to_string_lossy();
    // Edges are tied to a revision. Outside a repository, or before its first
    // commit, the session card is still useful.
    if !file.is_empty()
        && let Ok(vcs_rev) = hub_trace::revision(root)
    {
        let start = u32::try_from(v["line_start"].as_u64().unwrap_or(1))?;
        hub_trace::record(
            &s,
            &AgentTraceEdge {
                repo_id: hub_trace::repo(root),
                file_path: path.to_string(),
                line_start: start,
                line_end: u32::try_from(v["line_end"].as_u64().unwrap_or(start as u64))?,
                vcs_rev,
                session_id: id.clone(),
            },
        )?;
    }
    let summary = clean(&format!(
        "{} {} {}",
        v["tool_name"].as_str().unwrap_or(event),
        path,
        v["summary"].as_str().unwrap_or_default()
    ));
    let err = v["error"].as_str().map(clean);
    s.db.execute("INSERT INTO cards(session,summary,updated,error) VALUES(?,?,?,?) ON CONFLICT(session) DO UPDATE SET summary=CASE WHEN ?5 THEN excluded.summary ELSE summary END, updated=excluded.updated,error=coalesce(excluded.error,error)",params![id,summary,now(),err,event!="SessionEnd"||v["summary"].is_string()])?;
    atomic_write(&toc, hub_trace::cards(&s)?.as_bytes())?;
    Ok(String::new())
}
/// Gemini expects exactly one JSON object per hook response.
pub fn gemini(home: &Path, event: &str, input: &Value, root: &Path) -> Result<Value> {
    let event = canonical(event).context("unknown Gemini hook event")?;
    let text = handle(home, event, input, root)?;
    if event == "SessionStart" && !text.is_empty() {
        Ok(
            serde_json::json!({"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":text}}),
        )
    } else {
        Ok(serde_json::json!({}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn event_spellings() {
        for (expected, names) in [
            (
                "SessionStart",
                ["SessionStart", "session-start", "session_start"],
            ),
            (
                "PostToolUse",
                ["PostToolUse", "post-tool-use", "after-tool"],
            ),
            ("PostToolUse", ["AfterTool", "after_tool", "postToolUse"]),
            ("SessionEnd", ["SessionEnd", "session-end", "sessionEnd"]),
        ] {
            for name in names {
                assert_eq!(canonical(name), Some(expected));
            }
        }
        for name in ["", "-", "PreToolUse", "session start"] {
            assert_eq!(canonical(name), None);
        }
    }
    #[test]
    fn edits_outside_a_repository_still_leave_a_card() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("state");
        let v = serde_json::json!({"session_id":"abc","tool_name":"Edit",
            "tool_input":{"file_path":dir.path().join("notes.md")}});
        handle(&home, "PostToolUse", &v, dir.path())?;
        assert!(session_start(&home)?.contains("Edit notes.md"));
        let edges = Store::open(&home)?
            .db
            .query_row("SELECT count(*) FROM edges", [], |r| r.get::<_, i64>(0))?;
        assert_eq!(edges, 0);
        Ok(())
    }
    #[test]
    fn cached_scrubbed_card() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let v = serde_json::json!({"session_id":"abc","summary":"foo password=bad"});
        handle(home, "PostToolUse", &v, home)?;
        let text = handle(home, "SessionStart", &Value::Null, home)?;
        assert!(text.contains("foo") && !text.contains("bad"));
        Ok(())
    }
}
