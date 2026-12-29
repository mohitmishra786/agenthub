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

mod state;
pub use state::{Change, State, clean_diff, state};

fn run(root: &Path, bin: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(bin).args(args).current_dir(root).output()?;
    ensure!(out.status.success(), "{bin} could not read workspace state");
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
/// Options for Git in a repository whose settings may come from an agent. They must not
/// be able to start programs, because this runs outside the sandbox of the agent.
fn safe_settings(root: &Path) -> Vec<String> {
    let mut all = vec![
        "-c".to_owned(),
        "core.fsmonitor=false".into(),
        "-c".into(),
        "core.hooksPath=/dev/null".into(),
    ];
    let filters = run(
        root,
        "git",
        &["config", "--get-regexp", r"^filter\..*\.(clean|process)$"],
    );
    for line in filters.unwrap_or_default().lines() {
        let Some((key, command)) = line.split_once(' ') else {
            continue;
        };
        if command.starts_with("git-lfs ") && !command.contains([';', '&', '|', '$', '`', '\n']) {
            continue;
        }
        let name = key.rsplit_once('.').map_or(key, |(name, _)| name);
        for (setting, value) in [("clean", ""), ("process", ""), ("required", "false")] {
            all.extend(["-c".into(), format!("{name}.{setting}={value}")]);
        }
    }
    all
}
fn git(root: &Path, args: &[&str]) -> Result<String> {
    let mut all = safe_settings(root);
    all.extend(args.iter().map(|a| a.to_string()));
    run(
        root,
        "git",
        &all.iter().map(String::as_str).collect::<Vec<_>>(),
    )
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
    Ok(git(root, &["rev-parse", "HEAD"])?.trim().into())
}
pub fn diff(root: &Path) -> Result<String> {
    if root.join(".jj").is_dir()
        && let Ok(out) = run(root, "jj", &["diff", "--git"])
    {
        return Ok(clean(&out));
    }
    Ok(clean(&git(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            // Looking into them would use their own settings.
            "--ignore-submodules=dirty",
            "HEAD",
            "--",
        ],
    )?))
}
/// Lines that stand for a whole file.
pub const WHOLE: (u32, u32) = (1, u32::MAX);
/// Where a file is, independent of the session that changed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The repository, or the folder of a file outside of one.
    pub repo: String,
    /// Relative to the checkout.
    pub path: String,
    /// The checkout, unless there is none.
    pub checkout: Option<PathBuf>,
}
/// Finds the innermost repository of an absolute path. The file and its folders may
/// be gone by now.
pub fn locate(file: &Path) -> Option<Place> {
    let (mut dir, name) = (file.parent()?, file.file_name()?);
    let mut rest = PathBuf::from(name);
    let real = loop {
        if let Ok(real) = dir.canonicalize() {
            break real;
        }
        rest = Path::new(dir.file_name()?).join(rest);
        dir = dir.parent()?;
    };
    let checkout = real
        .ancestors()
        .find(|d| git_root(d).or_else(|| jj_root(d)).is_some())
        .map(PathBuf::from);
    let top = checkout.as_deref().unwrap_or(&real);
    let path = real.strip_prefix(top).ok()?.join(rest);
    Some(Place {
        repo: repo(top),
        path: clean(path.to_str()?),
        checkout,
    })
}
/// Links a session to lines of a file. An empty revision means that nobody knows it.
pub fn record(s: &Store, e: &AgentTraceEdge, origin: Option<&str>, ts: Option<i64>) -> Result<()> {
    ensure!(
        e.line_start > 0 && e.line_end >= e.line_start,
        "invalid line range"
    );
    s.db.prepare_cached(
        "INSERT INTO edges(repo,path,lo,hi,rev,session,origin,ts) VALUES(?,?,?,?,?,?,?,?)
         ON CONFLICT DO UPDATE SET origin=coalesce(origin,excluded.origin),
           ts=max(coalesce(ts,0),coalesce(excluded.ts,0))",
    )?
    .execute(params![
        clean(&e.repo_id),
        clean(&e.file_path),
        e.line_start,
        e.line_end,
        clean(&e.vcs_rev),
        clean(&e.session_id),
        origin,
        ts
    ])?;
    Ok(())
}
/// Sessions that changed lines of a file, the latest first. `scope` is the folder that
/// a relative path starts from, or the identifier of a repository.
pub fn lookup(
    s: &Store,
    scope: &str,
    path: &str,
    lo: u32,
    hi: u32,
    revision: Option<&str>,
) -> Result<Vec<Value>> {
    let place = if Path::new(scope).is_absolute() || Path::new(path).is_absolute() {
        locate(&normal(&Path::new(scope).join(path))).map(|p| (p.repo, p.path))
    } else {
        None
    };
    let (repo, file) = place.unwrap_or_else(|| (scope.into(), clean(path)));
    // One session with many edits must not hide the others.
    let mut stmt = s.db.prepare(
        "SELECT lo,hi,rev,session,origin,ts FROM (
           SELECT *,row_number() OVER (PARTITION BY session ORDER BY ts DESC,lo,hi) AS n FROM (
             SELECT lo,hi,max(rev) AS rev,session,max(origin) AS origin,max(ts) AS ts FROM edges
             WHERE repo=?1 AND path=?2 AND hi>=?3 AND lo<=?4 AND (?5 IS NULL OR rev=?5)
             GROUP BY session,lo,hi))
         WHERE n<=10 ORDER BY max(ts) OVER (PARTITION BY session) DESC,session,lo,hi LIMIT 100",
    )?;
    let rows = stmt.query_map(params![repo, file, lo, hi, revision], |r| {
        let lines = (r.get::<_, u32>(0)?, r.get::<_, u32>(1)?);
        let mut edge = json!({"path":path,"session":r.get::<_,String>(3)?});
        if lines != WHOLE {
            edge["start"] = json!(lines.0);
            edge["end"] = json!(lines.1);
        }
        let texts = [
            ("rev", r.get::<_, Option<String>>(2)?),
            ("origin", r.get(4)?),
        ];
        for (key, text) in texts {
            if let Some(text) = text.filter(|t| !t.is_empty()) {
                edge[key] = json!(text);
            }
        }
        if let Some(ts) = r.get::<_, Option<i64>>(5)?.filter(|ts| *ts > 0) {
            edge["timestamp"] = json!(ts / 1000);
        }
        Ok(edge)
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
/// Without `.` and `..`, which also works for files that do not exist.
fn normal(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            part => out.push(part),
        }
    }
    out
}
/// The latest sessions of one project, or of all projects.
pub fn cards(s: &Store, project: Option<&str>) -> Result<String> {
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
    #[test]
    fn settings_of_a_repository_start_no_programs() -> Result<()> {
        let t = tempfile::tempdir()?;
        let dir = t.path();
        fs::write(dir.join("a"), "one\n")?;
        fs::write(dir.join(".gitattributes"), "a filter=evil\n")?;
        repository(dir, &["init", "-q"])?;
        repository(dir, &["add", "."])?;
        repository(dir, &["commit", "-q", "-m", "first"])?;
        for key in [
            "filter.evil.clean",
            "filter.evil.process",
            "core.fsmonitor",
            "diff.external",
        ] {
            let command = format!("sh -c 'touch {}/ran; cat'", dir.display());
            repository(dir, &["config", key, &command])?;
        }
        repository(dir, &["config", "filter.evil.required", "true"])?;
        fs::write(dir.join("a"), "two\n")?;
        assert!(diff(dir)?.contains("+two"));
        revision(dir)?;
        assert!(!dir.join("ran").exists());
        Ok(())
    }
    fn repository(dir: &Path, args: &[&str]) -> Result<()> {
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
        repository(&main, &["init", "-q"])?;
        repository(&main, &["commit", "-q", "--allow-empty", "-m", "first"])?;
        repository(&main, &["worktree", "add", "-q", "../side"])?;
        let side = top.join("side/nested");
        fs::create_dir(&side)?;
        for dir in [&main, &main.join("src/deep"), &top.join("side"), &side] {
            assert_eq!(project(dir), main, "{dir:?}");
            assert_eq!(repo(dir), repo(&main));
        }
        assert_eq!(project(&plain), plain);
        assert_ne!(repo(&plain), repo(&top.join("plain")));

        // A linked worktree of a bare repository belongs to that repository.
        repository(&top, &["clone", "-q", "--bare", "main", "bare.git"])?;
        repository(&top.join("bare.git"), &["worktree", "add", "-q", "../tree"])?;
        assert_eq!(project(&top.join("tree")), top.join("bare.git"));

        // A submodule is a project. A broken link is not.
        repository(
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
    fn edge(repo: &str, path: &str, lines: (u32, u32), rev: &str, session: &str) -> AgentTraceEdge {
        AgentTraceEdge {
            repo_id: repo.into(),
            file_path: path.into(),
            line_start: lines.0,
            line_end: lines.1,
            vcs_rev: rev.into(),
            session_id: session.into(),
        }
    }
    #[test]
    fn intersection_and_revision() -> Result<()> {
        let t = tempfile::tempdir()?;
        let s = Store::open(t.path())?;
        record(&s, &edge("r", "main.rs", (2, 5), "v", "a"), None, None)?;
        assert_eq!(lookup(&s, "r", "main.rs", 5, 9, None)?.len(), 1);
        assert!(lookup(&s, "r", "main.rs", 1, 6, Some("other"))?.is_empty());
        assert!(lookup(&s, "r", "main.rs", 6, 10, None)?.is_empty());
        // The log reports the same edit without the revision.
        record(
            &s,
            &edge("r", "main.rs", (2, 5), "", "a"),
            Some("claude"),
            Some(9000),
        )?;
        let found = lookup(&s, "r", "main.rs", 1, 9, None)?;
        assert_eq!(
            found,
            [
                json!({"path":"main.rs","session":"a","start":2,"end":5,"rev":"v","origin":"claude","timestamp":9})
            ]
        );
        // A busy session leaves room for the others, and the latest one comes first.
        for n in 1..200 {
            record(
                &s,
                &edge("r", "main.rs", (n, n), "", "busy"),
                None,
                Some(1000),
            )?;
        }
        record(
            &s,
            &edge("r", "main.rs", WHOLE, "", "new"),
            None,
            Some(99000),
        )?;
        let found = lookup(&s, "r", "main.rs", 1, u32::MAX, None)?;
        assert_eq!(found.len(), 12);
        assert_eq!(
            found[0],
            json!({"path":"main.rs","session":"new","timestamp":99})
        );
        Ok(())
    }
    #[test]
    fn files_belong_to_the_innermost_repository() -> Result<()> {
        let t = tempfile::tempdir()?;
        let top = t.path().canonicalize()?;
        let (outer, inner) = (top.join("outer"), top.join("outer/deps/inner"));
        fs::create_dir_all(inner.join("src"))?;
        for dir in [&outer, &inner] {
            repository(dir, &["init", "-q"])?;
            repository(dir, &["commit", "-q", "--allow-empty", "-m", "first"])?;
        }
        repository(&outer, &["worktree", "add", "-q", "../side"])?;
        let at = |file: PathBuf| locate(&file).map(|p| (p.repo, p.path)).unwrap();
        assert_eq!(at(outer.join("a.rs")), (repo(&outer), "a.rs".into()));
        assert_eq!(
            at(inner.join("src/b.rs")),
            (repo(&inner), "src/b.rs".into())
        );
        // Folders that are gone, and another checkout of the same repository.
        assert_eq!(
            at(inner.join("x/y/z.rs")),
            (repo(&inner), "x/y/z.rs".into())
        );
        assert_eq!(at(top.join("side/a.rs")), (repo(&outer), "a.rs".into()));
        assert_eq!(at(top.join("plain.txt")), (repo(&top), "plain.txt".into()));

        let s = Store::open(&top.join("state"))?;
        record(
            &s,
            &edge(&repo(&inner), "src/b.rs", WHOLE, "", "x"),
            None,
            None,
        )?;
        // Found from any folder, by a relative or an absolute path.
        for (scope, path) in [
            (&inner, "src/b.rs".to_owned()),
            (&outer, "deps/inner/src/b.rs".into()),
            (&outer, "./deps/../deps/inner/src/b.rs".into()),
            (&top, inner.join("src/b.rs").display().to_string()),
        ] {
            let found = lookup(&s, scope.to_str().unwrap(), &path, 1, 9, None)?;
            assert_eq!(found.len(), 1, "{path}");
        }
        assert!(lookup(&s, outer.to_str().unwrap(), "src/b.rs", 1, 9, None)?.is_empty());
        Ok(())
    }
}
