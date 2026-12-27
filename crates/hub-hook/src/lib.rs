//! Cache a bounded SessionStart table of contents outside the CLI startup path.
use anyhow::{Context, Result};
use hub_redact::clean;
use hub_schema::{AgentTraceEdge, atomic_write, now};
use hub_store::{Store, rusqlite::params};
use serde_json::Value;
use std::path::Path;
pub const TOC_TOKENS: usize = 300;
pub fn handle(home: &Path, event: &str, v: &Value, root: &Path) -> Result<String> {
    let toc = home.join("toc.txt");
    if event == "SessionStart" {
        return match std::fs::read_to_string(toc) {
            Ok(s) => Ok(s.chars().take(TOC_TOKENS * 4).collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(e.into()),
        };
    }
    anyhow::ensure!(
        matches!(event, "PostToolUse" | "SessionEnd"),
        "unknown lifecycle event"
    );
    let s = Store::open(home)?;
    hub_trace::init(&s)?;
    let id = clean(v["session_id"].as_str().context("session_id required")?);
    let file = v["file_path"]
        .as_str()
        .or_else(|| v.pointer("/tool_input/file_path")?.as_str())
        .unwrap_or("");
    let path = Path::new(file)
        .strip_prefix(root)
        .unwrap_or(Path::new(file))
        .to_string_lossy();
    if !file.is_empty() {
        let start = u32::try_from(v["line_start"].as_u64().unwrap_or(1))?;
        hub_trace::record(
            &s,
            &AgentTraceEdge {
                repo_id: hub_trace::repo(root),
                file_path: path.to_string(),
                line_start: start,
                line_end: u32::try_from(v["line_end"].as_u64().unwrap_or(start as u64))?,
                vcs_rev: hub_trace::revision(root)?,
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
    s.db.execute("INSERT INTO cards VALUES(?,?,?,?) ON CONFLICT(session) DO UPDATE SET summary=CASE WHEN ?5 THEN excluded.summary ELSE summary END, updated=excluded.updated,error=coalesce(excluded.error,error)",params![id,summary,now(),err,event!="SessionEnd"||v["summary"].is_string()])?;
    atomic_write(&toc, hub_trace::cards(&s)?.as_bytes())?;
    Ok(String::new())
}
#[cfg(test)]
mod tests {
    use super::*;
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
