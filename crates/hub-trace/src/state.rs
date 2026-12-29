//! The state of a repository right now, within a fixed time. A large one may take
//! seconds, and then the reader learns which command to run.
use super::*;
use std::{
    process::{Child, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

/// Bytes read of one answer.
const LIMIT: u64 = 8 << 20;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Change {
    /// Two letters as in `git status --short`.
    pub code: String,
    pub path: String,
}
#[derive(Debug, Clone, Default)]
pub struct State {
    /// The checkout.
    pub root: PathBuf,
    pub branch: Option<String>,
    pub head: Option<String>,
    /// Commits that the branch is ahead of and behind its upstream.
    pub distance: Option<(u32, u32)>,
    pub changes: Vec<Change>,
    /// All changes since the last commit. It may contain secrets.
    pub diff: Option<String>,
    /// The latest commits, one per line.
    pub log: Vec<String>,
    /// Commands that took too long.
    pub late: Vec<&'static str>,
}

/// Masks secrets in a diff. The marks at the start of its lines would join words that
/// have nothing to do with each other, and hide a token that is wrapped.
pub fn clean_diff(diff: &str) -> String {
    if diff.contains("PRIVATE KEY-----") {
        // A block of several lines, which may have only a few changed ones.
        return clean(diff);
    }
    let mark = |line: &str| line.chars().next().filter(|c| " +-".contains(*c));
    let mut out = String::with_capacity(diff.len());
    let mut lines = diff.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        let Some(m) = mark(line) else {
            out.push_str(&clean(line));
            continue;
        };
        let mut block = line[1..].to_owned();
        while let Some(next) = lines.next_if(|l| mark(l) == Some(m)) {
            block.push_str(&next[1..]);
        }
        for line in clean(&block).split_inclusive('\n') {
            out.push(m);
            out.push_str(line);
        }
    }
    out
}

struct Job {
    name: &'static str,
    child: Child,
    answer: mpsc::Receiver<Vec<u8>>,
}
impl Job {
    fn start(root: &Path, name: &'static str, args: &[String]) -> Result<Self> {
        let mut child = Command::new("git")
            .args(args)
            .current_dir(root)
            // Never wait for or take a lock that an agent needs.
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut out = child.stdout.take().unwrap();
        let (tx, answer) = mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = vec![];
            let _ = out.by_ref().take(LIMIT).read_to_end(&mut bytes);
            let _ = tx.send(bytes);
        });
        Ok(Self {
            name,
            child,
            answer,
        })
    }
    /// The answer, unless it takes longer. Ends the program in any case.
    fn finish(mut self, end: Instant) -> std::result::Result<Option<String>, &'static str> {
        let left = end.saturating_duration_since(Instant::now());
        let answer = self.answer.recv_timeout(left);
        let full = answer.as_ref().is_ok_and(|b| b.len() as u64 == LIMIT);
        if answer.is_err() || full {
            let _ = self.child.kill();
        }
        let ok = self.child.wait().is_ok_and(|s| s.success());
        match answer {
            Ok(bytes) if ok || full => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
            Ok(_) => Ok(None),
            Err(_) => Err(self.name),
        }
    }
}
/// Reads the state of the repository around `dir`, or nothing outside of one.
pub fn state(dir: &Path, within: Duration) -> Option<State> {
    let end = Instant::now() + within;
    let dir = dir.canonicalize().ok()?;
    let root = dir.ancestors().find(|d| git_root(d).is_some())?.to_owned();
    let safe = safe_settings(&root);
    let start = |name: &'static str, args: &[&str]| {
        let all: Vec<String> = safe
            .iter()
            .cloned()
            .chain(args.iter().map(|a| a.to_string()))
            .collect();
        Job::start(&root, name, &all).ok()
    };
    let jobs = [
        start(
            "git status",
            &[
                "status",
                "--porcelain=v2",
                "--branch",
                "-z",
                "--ignore-submodules=dirty",
            ],
        ),
        start(
            "git diff HEAD",
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--ignore-submodules=dirty",
                "HEAD",
                "--",
            ],
        ),
        start(
            "git log",
            &[
                "log",
                "--no-color",
                "--no-show-signature",
                "-4",
                "--format=%h %s",
            ],
        ),
    ];
    let mut s = State {
        root,
        ..Default::default()
    };
    let mut answers = jobs.map(|job| match job.map(|j| j.finish(end)) {
        Some(Ok(answer)) => answer,
        Some(Err(name)) => {
            s.late.push(name);
            None
        }
        None => None,
    });
    if let Some(text) = &answers[0] {
        read_status(text, &mut s);
    }
    s.diff = answers[1].take();
    s.log = answers[2]
        .take()
        .unwrap_or_default()
        .lines()
        .map(clean)
        .collect();
    if s.branch.is_none() {
        // Always known, also when the status takes too long.
        let private = pointer(&s.root.join(".git"))
            .and_then(|p| Some(s.root.join(p.strip_prefix("gitdir:")?.trim())))
            .unwrap_or_else(|| s.root.join(".git"));
        let head = pointer(&private.join("HEAD")).unwrap_or_default();
        s.branch = head
            .trim()
            .strip_prefix("ref: refs/heads/")
            .map(str::to_owned);
    }
    Some(s)
}
fn read_status(text: &str, s: &mut State) {
    let mut parts = text.split('\0');
    while let Some(line) = parts.next() {
        let Some((mark, rest)) = line.split_once(' ') else {
            continue;
        };
        let mut add = |code: &str, path: &str| {
            s.changes.push(Change {
                code: code.replace('.', " "),
                path: clean(path),
            })
        };
        match mark {
            "#" => match rest.split_once(' ') {
                Some(("branch.oid", id)) if id != "(initial)" => s.head = Some(id.into()),
                Some(("branch.head", name)) => s.branch = Some(clean(name)),
                Some(("branch.ab", ab)) => {
                    let mut n = ab
                        .split(' ')
                        .filter_map(|n| n.trim_start_matches(['+', '-']).parse().ok());
                    s.distance = n.next().zip(n.next());
                }
                _ => {}
            },
            "1" => {
                let f: Vec<_> = rest.splitn(8, ' ').collect();
                if let (Some(code), Some(path)) = (f.first(), f.get(7)) {
                    add(code, path);
                }
            }
            "2" => {
                let f: Vec<_> = rest.splitn(9, ' ').collect();
                if let (Some(code), Some(path)) = (f.first(), f.get(8)) {
                    add(code, path);
                }
                // The old name follows.
                parts.next();
            }
            "u" => {
                let f: Vec<_> = rest.splitn(10, ' ').collect();
                if let Some(path) = f.get(9) {
                    add("UU", path);
                }
            }
            "?" => add("??", rest),
            _ => {}
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn marks_of_a_diff_do_not_join_words() {
        let good = "--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -1,2 +1,3 @@ [dependencies]\n hub-capsule.workspace = true\n+hub-handoff.workspace = true\n hub-ingest.workspace = true\n";
        assert_eq!(clean_diff(good), good);
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        for bad in [
            format!("+key: {token}\n"),
            format!(
                "-a\n+key = \\\n+  {}\n+  {}\n b\n",
                &token[..20],
                &token[20..]
            ),
            format!(" -----BEGIN PRIVATE KEY-----\n-{token}\n+abc\n -----END PRIVATE KEY-----\n"),
        ] {
            let text = clean_diff(&bad);
            assert!(
                !text.contains(&token[4..20]) && !text.contains(&token[20..]),
                "{text}"
            );
        }
    }
    #[test]
    fn reads_changes_and_respects_the_time() -> Result<()> {
        let t = tempfile::tempdir()?;
        let dir = t.path();
        let sh = |args: &[&str]| run(dir, "git", args);
        assert!(state(dir, Duration::from_secs(9)).is_none());
        sh(&["init", "-q", "-b", "topic"])?;
        fs::write(dir.join("a b"), "one\n")?;
        fs::write(dir.join("c"), "one\n")?;
        sh(&["add", "."])?;
        sh(&[
            "-c",
            "user.name=n",
            "-c",
            "user.email=e@example.org",
            "commit",
            "-qm",
            "first",
        ])?;
        fs::write(dir.join("a b"), "two\n")?;
        fs::write(dir.join("new"), "x")?;
        sh(&["mv", "c", "d"])?;
        fs::create_dir(dir.join("sub"))?;
        let s = state(&dir.join("sub"), Duration::from_secs(9)).unwrap();
        assert_eq!((s.branch.as_deref(), s.late.len()), (Some("topic"), 0));
        assert!(s.head.is_some_and(|h| h.len() == 40) && s.log[0].ends_with(" first"));
        let codes: Vec<_> = s
            .changes
            .iter()
            .map(|c| (c.code.as_str(), c.path.as_str()))
            .collect();
        assert_eq!(codes, [(" M", "a b"), ("R ", "d"), ("??", "new")]);
        assert!(s.diff.unwrap().contains("+two"));
        // Without any time left, the branch is still known.
        let s = state(dir, Duration::ZERO).unwrap();
        assert_eq!(s.branch.as_deref(), Some("topic"));
        // An answer that is already there counts, and a slow command is named.
        let slow = ["-c", "alias.wait=!sleep 2", "wait"].map(str::to_owned);
        let job = Job::start(dir, "git wait", &slow)?;
        let begin = Instant::now();
        assert_eq!(
            job.finish(begin + Duration::from_millis(50)),
            Err("git wait")
        );
        assert!(begin.elapsed() < Duration::from_secs(1));
        Ok(())
    }
}
