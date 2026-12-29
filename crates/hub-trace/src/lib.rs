//! Revision-aware, deterministic session indexing.
use anyhow::{Result, ensure};
use hub_redact::clean;
use hub_schema::AgentTraceEdge;
use hub_store::{Store, hash, rusqlite::params};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

fn run(root: &Path, bin: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(bin).args(args).current_dir(root).output()?;
    ensure!(out.status.success(), "{bin} could not read workspace state");
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
/// Find the main root of the repository around `dir`, or `dir` itself without
/// one. This runs at every session start, so it starts no Git or jj process.
pub fn project(dir: &Path) -> PathBuf {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.into());
    dir.ancestors()
        .find_map(|d| git_root(d).or_else(|| jj_root(d)))
        .unwrap_or(dir)
}
fn git_root(dir: &Path) -> Option<PathBuf> {
    let git = dir.join(".git");
    if git.join("HEAD").is_file() {
        return Some(dir.into());
    }
    let private = dir.join(pointer(&git)?.strip_prefix("gitdir:")?.trim());
    if !private.join("HEAD").is_file() {
        return None;
    }
    // Only linked worktrees share a directory. Submodules are projects themselves.
    let main = pointer(&private.join("commondir"))
        .and_then(|common| private.join(common.trim()).canonicalize().ok())
        .map(|common| match common.parent() {
            Some(root) if common.ends_with(".git") => root.into(),
            _ => common,
        });
    Some(main.unwrap_or_else(|| dir.into()))
}
fn jj_root(dir: &Path) -> Option<PathBuf> {
    let jj = dir.join(".jj");
    let repo = jj.join("repo");
    if repo.is_dir() {
        return Some(dir.into());
    }
    // Further workspaces point to `.jj/repo` of the first one.
    let main = jj.join(pointer(&repo)?.trim()).canonicalize().ok()?;
    Some(main.parent()?.parent()?.into())
}
/// Read a small file that names another path.
fn pointer(path: &Path) -> Option<String> {
    let mut text = String::new();
    let file = fs::File::open(path).ok()?;
    file.metadata().ok()?.is_file().then_some(())?;
    file.take(4096).read_to_string(&mut text).ok()?;
    Some(text)
}
/// A stable identifier for the project around `dir`.
pub fn repo(dir: &Path) -> String {
    hash(project(dir).as_os_str().as_encoded_bytes())[..16].to_string()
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
    s.db.execute_batch("CREATE TABLE IF NOT EXISTS edges(repo TEXT,path TEXT,lo INTEGER,hi INTEGER,rev TEXT,session TEXT,PRIMARY KEY(repo,path,rev,lo,hi,session));")?;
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
/// The latest sessions of one project, or of all projects.
pub fn cards(s: &Store, project: Option<&str>) -> Result<String> {
    init(s)?;
    let mut stmt = s.db.prepare(
        "SELECT session,summary FROM cards WHERE ?1 IS NULL OR project=?1
         ORDER BY updated DESC,session LIMIT 6",
    )?;
    let mut out = String::new();
    for row in stmt.query_map([project], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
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
    fn git(dir: &Path, args: &[&str]) -> Result<()> {
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let out = Command::new("git")
            .args(identity)
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()?;
        ensure!(out.status.success(), "{out:?}");
        Ok(())
    }
    #[test]
    fn projects_are_repositories_or_single_folders() -> Result<()> {
        let t = tempfile::tempdir()?;
        let top = t.path().canonicalize()?;
        let (main, plain) = (top.join("main"), top.join("plain/inner"));
        fs::create_dir_all(main.join("src/deep"))?;
        fs::create_dir_all(&plain)?;
        // Not a repository, so it must not collect the folders below it.
        fs::create_dir(top.join(".git"))?;
        git(&main, &["init", "-q"])?;
        git(&main, &["commit", "-q", "--allow-empty", "-m", "first"])?;
        git(&main, &["worktree", "add", "-q", "../side"])?;
        let side = top.join("side/nested");
        fs::create_dir(&side)?;
        for dir in [&main, &main.join("src/deep"), &top.join("side"), &side] {
            assert_eq!(project(dir), main, "{dir:?}");
            assert_eq!(repo(dir), repo(&main));
        }
        assert_eq!(project(&plain), plain);
        assert_ne!(repo(&plain), repo(&top.join("plain")));

        // A linked worktree of a bare repository belongs to that repository.
        git(&top, &["clone", "-q", "--bare", "main", "bare.git"])?;
        git(&top.join("bare.git"), &["worktree", "add", "-q", "../tree"])?;
        assert_eq!(project(&top.join("tree")), top.join("bare.git"));

        // A submodule is a project. A broken link is not.
        git(
            &main,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                "../bare.git",
                "sub",
            ],
        )?;
        assert_eq!(project(&main.join("sub")), main.join("sub"));
        fs::write(plain.join(".git"), "gitdir: /missing/place")?;
        assert_eq!(project(&plain), plain);

        // jj without Git, and a second workspace of it.
        let (jj, second) = (top.join("jj"), top.join("second"));
        fs::create_dir_all(jj.join(".jj/repo"))?;
        fs::create_dir_all(second.join(".jj"))?;
        fs::create_dir_all(jj.join("src"))?;
        fs::write(second.join(".jj/repo"), "../../jj/.jj/repo")?;
        assert_eq!(project(&jj.join("src")), jj);
        assert_eq!(project(&second), jj);
        Ok(())
    }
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
