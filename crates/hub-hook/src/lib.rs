//! Cache a bounded SessionStart table of contents outside the CLI startup path.
use anyhow::{Context, Result};
use hub_adapters::events::{self, Edit};
use hub_redact::{clean, identity};
use hub_schema::{AgentTraceEdge, cache_write, now, private_dir};
use hub_store::{Store, millis, rusqlite::params};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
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
/// Which sessions a TOC lists.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scope {
    /// Those of the repository around the folder, or of exactly this folder.
    Project,
    /// All, including those without a known project.
    All,
}
fn toc(home: &Path, project: &str) -> PathBuf {
    home.join("toc").join(format!("{project}.txt"))
}
/// Read only a bounded, precomputed TOC, even during a cold start.
pub fn session_start(home: &Path, root: &Path, scope: Scope) -> Result<String> {
    use std::io::Read;
    let path = match scope {
        Scope::Project => toc(home, &hub_trace::repo(root)),
        Scope::All => home.join("toc.txt"),
    };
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
/// Session starts must not wait for the database, so their times go to a small file.
const STARTS: &str = "session-starts.log";
fn note_start(home: &Path, elapsed: Duration) {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let line = format!("{} {}\n", millis(), elapsed.as_micros());
    let file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(home.join(STARTS));
    // It is only a statistic, and without a store there is no folder for it.
    if let Ok(mut file) = file {
        if file.metadata().is_ok_and(|m| m.len() > 256 * 1024) {
            let _ = file.set_len(0);
        }
        let _ = file.write_all(line.as_bytes());
    }
}
/// Times of session starts since `since`, in milliseconds.
pub fn starts(home: &Path, since: i64) -> Vec<f64> {
    let text = std::fs::read_to_string(home.join(STARTS)).unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let (ts, micros) = line.split_once(' ')?;
            (ts.parse::<i64>().ok()? >= since).then_some(micros.parse::<f64>().ok()? / 1000.0)
        })
        .collect()
}
/// Files that the event says were changed.
fn edits(v: &Value, root: &Path) -> Result<Vec<Edit>> {
    if let Some(file) = v["file_path"].as_str().filter(|f| !f.is_empty()) {
        let lines = match (v["line_start"].as_u64(), v["line_end"].as_u64()) {
            (Some(start), end) => {
                Some((u32::try_from(start)?, u32::try_from(end.unwrap_or(start))?))
            }
            _ => None,
        };
        let path = root.join(file);
        return Ok(vec![Edit { path, lines }]);
    }
    let cwd = v["cwd"].as_str().map_or(root, Path::new);
    let known = events::claude_result(&v["tool_response"], Some(cwd));
    if !known.is_empty() {
        return Ok(known);
    }
    let tool = v["tool_name"].as_str().unwrap_or_default();
    Ok(events::edits(tool, &v["tool_input"], Some(cwd)))
}
/// Record an event. Session starts only read, see `session_start`.
fn handle(home: &Path, event: &str, v: &Value, root: &Path) -> Result<()> {
    let start = Instant::now();
    let s = Store::open(home)?;
    let result = store(&s, home, event, v, root);
    s.timing("hook", event, None, start.elapsed(), result.is_ok())?;
    result
}
fn store(s: &Store, home: &Path, event: &str, v: &Value, root: &Path) -> Result<()> {
    let project = hub_trace::repo(root);
    let id = identity(v["session_id"].as_str().context("session_id required")?);
    let edits = edits(v, root)?;
    let path = edits.first().map_or(Path::new(""), |e| &e.path);
    let path = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
    // These edges are tied to a revision. Outside a repository, or before its first
    // commit, the session card is still useful.
    let mut revisions = HashMap::new();
    for edit in &edits {
        let Some(place) = hub_trace::locate(&edit.path) else {
            continue;
        };
        let Some(checkout) = place.checkout else {
            continue;
        };
        let revision = revisions
            .entry(checkout)
            .or_insert_with_key(|dir| hub_trace::revision(dir).ok());
        let Some(vcs_rev) = revision else {
            continue;
        };
        let (line_start, line_end) = edit.lines.unwrap_or(hub_trace::WHOLE);
        hub_trace::record(
            s,
            &AgentTraceEdge {
                repo_id: place.repo,
                file_path: place.path,
                line_start,
                line_end,
                vcs_rev: vcs_rev.clone(),
                session_id: id.clone(),
            },
            None,
            Some(millis()),
        )?;
    }
    let summary = clean(&format!(
        "{} {} {}",
        v["tool_name"].as_str().unwrap_or(event),
        path,
        v["summary"].as_str().unwrap_or_default()
    ));
    let err = v["error"].as_str().map(clean);
    // A session belongs to the project where it was first seen.
    let project: String = s.db.query_row(
        "INSERT INTO cards(session,summary,updated,error,project) VALUES(?,?,?,?,?6)
         ON CONFLICT(session) DO UPDATE SET
           summary=CASE WHEN ?5 THEN excluded.summary ELSE summary END, updated=excluded.updated,
           error=coalesce(excluded.error,error), project=coalesce(project,excluded.project)
         RETURNING project",
        params![
            id,
            summary,
            now(),
            err,
            event != "SessionEnd" || v["summary"].is_string(),
            project
        ],
        |r| r.get(0),
    )?;
    private_dir(&home.join("toc"))?;
    let latest = hub_trace::cards(s, Some(&project))?;
    cache_write(&toc(home, &project), latest.as_bytes())?;
    cache_write(&home.join("toc.txt"), hub_trace::cards(s, None)?.as_bytes())
}
/// The output of an event for harnesses that read plain text.
pub fn plain(home: &Path, event: &str, v: &Value, root: &Path, scope: Scope) -> Result<String> {
    let event = canonical(event).context("unknown lifecycle event")?;
    if event == "SessionStart" {
        let start = Instant::now();
        let text = session_start(home, root, scope)?;
        note_start(home, start.elapsed());
        return Ok(text);
    }
    handle(home, event, v, root)?;
    Ok(String::new())
}
/// Gemini expects exactly one JSON object per hook response.
pub fn gemini(home: &Path, event: &str, v: &Value, root: &Path, scope: Scope) -> Result<Value> {
    let text = plain(home, event, v, root, scope)?;
    if !text.is_empty() {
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
        let text = session_start(&home, dir.path(), Scope::Project)?;
        assert!(text.contains("Edit notes.md"));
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
        let text = plain(home, "SessionStart", &Value::Null, home, Scope::Project)?;
        assert!(text.contains("foo") && !text.contains("bad"));
        Ok(())
    }
    #[test]
    fn sessions_stay_in_their_project() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("state");
        let [a, b, c] = ["a", "b", "c"].map(|name| dir.path().join(name));
        for path in [&a, &b, &c] {
            std::fs::create_dir(path)?;
        }
        let edit = |id: &str, text: &str, root: &Path| {
            let v = serde_json::json!({"session_id":id,"summary":text});
            handle(&home, "PostToolUse", &v, root)
        };
        let read = |root: &Path, scope| session_start(&home, root, scope);
        edit("one", "first", &a)?;
        edit("two", "second", &b)?;
        // A card from before 0.2.0 has no project until its session continues.
        Store::open(&home)?.db.execute(
            "INSERT INTO cards(session,summary,updated) VALUES('old','unscoped',1)",
            [],
        )?;
        // A session that moves on is still listed where it began.
        edit("one", "moved", &b)?;
        let text = read(&a, Scope::Project)?;
        assert!(text.contains("moved") && !text.contains("second"));
        let text = read(&b, Scope::Project)?;
        assert!(text.contains("second") && !text.contains("moved"));
        assert_eq!(read(&c, Scope::Project)?, "");
        let text = read(&c, Scope::All)?;
        for word in ["moved", "second", "unscoped"] {
            assert!(text.contains(word), "{word}");
        }
        edit("old", "continued", &c)?;
        assert!(read(&c, Scope::Project)?.contains("continued"));
        Ok(())
    }
}
