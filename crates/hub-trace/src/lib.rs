//! Revision-aware, deterministic session indexing.
use anyhow::{Result, ensure};
use hub_redact::clean;
use hub_schema::AgentTraceEdge;
use hub_store::{Store, hash, rusqlite::params};
use serde_json::{Value, json};
use std::{path::Path, process::Command};

fn run(root: &Path, bin: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(bin).args(args).current_dir(root).output()?;
    ensure!(out.status.success(), "{bin} could not read workspace state");
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
pub fn repo(root: &Path) -> String {
    let path = run(root, "git", &["rev-parse", "--show-toplevel"])
        .unwrap_or_else(|_| root.display().to_string());
    hash(path.trim().as_bytes())[..16].to_string()
}
pub fn revision(root: &Path) -> Result<String> {
    if root.join(".jj").is_dir()
        && let Ok(id) = run(
            root,
            "jj",
            &["log", "-r", "@", "--no-graph", "-T", "commit_id"],
        )
    {
        return Ok(id.trim().to_owned());
    }
    Ok(run(root, "git", &["rev-parse", "HEAD"])?.trim().into())
}
pub fn diff(root: &Path) -> Result<String> {
    if root.join(".jj").is_dir()
        && let Ok(out) = run(root, "jj", &["diff", "--git"])
    {
        return Ok(clean(&out));
    }
    Ok(clean(&run(
        root,
        "git",
        &["diff", "--no-ext-diff", "--no-textconv", "HEAD", "--"],
    )?))
}
pub fn init(s: &Store) -> Result<()> {
    s.db.execute_batch("CREATE TABLE IF NOT EXISTS edges(repo TEXT,path TEXT,lo INTEGER,hi INTEGER,rev TEXT,session TEXT,PRIMARY KEY(repo,path,rev,lo,hi,session));
    CREATE TABLE IF NOT EXISTS cards(session TEXT PRIMARY KEY,summary TEXT,updated INTEGER,error TEXT);")?;
    Ok(())
}
pub fn record(s: &Store, e: &AgentTraceEdge) -> Result<()> {
    ensure!(
        e.line_start > 0 && e.line_end >= e.line_start,
        "invalid line range"
    );
    init(s)?;
    s.db.execute(
        "INSERT OR IGNORE INTO edges VALUES(?,?,?,?,?,?)",
        params![
            clean(&e.repo_id),
            clean(&e.file_path),
            e.line_start,
            e.line_end,
            clean(&e.vcs_rev),
            clean(&e.session_id)
        ],
    )?;
    Ok(())
}
pub fn lookup(
    s: &Store,
    repo: &str,
    path: &str,
    lo: u32,
    hi: u32,
    revision: Option<&str>,
) -> Result<Vec<Value>> {
    init(s)?;
    let mut stmt=s.db.prepare("SELECT lo,hi,rev,session FROM edges WHERE repo=?1 AND path=?2 AND hi>=?3 AND lo<=?4 AND (?5 IS NULL OR rev=?5) ORDER BY lo,hi,rev,session LIMIT 100")?;
    Ok(stmt.query_map(params![repo,path,lo,hi,revision],|r|Ok(json!({"path":path,"start":r.get::<_,u32>(0)?,"end":r.get::<_,u32>(1)?,"rev":r.get::<_,String>(2)?,"session":r.get::<_,String>(3)?})))?.collect::<Result<_,_>>()?)
}
pub fn cards(s: &Store) -> Result<String> {
    init(s)?;
    let mut stmt =
        s.db.prepare("SELECT session,summary FROM cards ORDER BY updated DESC,session LIMIT 6")?;
    let mut out = String::new();
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (id, text) = row?;
        out.push_str(&format!(
            "{} {}\n",
            id.chars().take(36).collect::<String>(),
            text.chars().take(135).collect::<String>()
        ))
    }
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn intersection_and_revision() -> Result<()> {
        let t = tempfile::tempdir()?;
        let s = Store::open(t.path())?;
        record(
            &s,
            &AgentTraceEdge {
                repo_id: "r".into(),
                file_path: "main.rs".into(),
                line_start: 2,
                line_end: 5,
                vcs_rev: "v".into(),
                session_id: "a".into(),
            },
        )?;
        assert_eq!(lookup(&s, "r", "main.rs", 5, 9, None)?.len(), 1);
        assert!(lookup(&s, "r", "main.rs", 1, 6, Some("other"))?.is_empty());
        assert!(lookup(&s, "r", "main.rs", 6, 10, None)?.is_empty());
        Ok(())
    }
}
