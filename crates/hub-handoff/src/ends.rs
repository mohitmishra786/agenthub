//! Which failures matter to the next agent: the ones that nobody fixed. A failure that
//! was fixed later is one line, and a search without a match is none at all.
use hub_store::Signal;

#[derive(Debug, Clone, PartialEq)]
pub struct DeadEnd {
    pub command: String,
    pub why: String,
    pub times: usize,
    pub ts: i64,
    pub blob: Option<String>,
    pub code: Option<i64>,
    /// Commands say more than a page that could not be read.
    pub shell: bool,
}
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    /// Never worked, the latest first.
    pub open: Vec<DeadEnd>,
    pub fixed: Vec<DeadEnd>,
    /// What the user refused.
    pub refused: Vec<DeadEnd>,
    /// Commands that threw work away.
    pub reverted: Vec<(i64, String)>,
    /// Checks that ran, the latest first, and whether they passed.
    pub checks: Vec<(i64, String, bool)>,
}

/// Programs whose first argument names what they do.
const FAMILIES: &[&str] = &[
    "cargo",
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "deno",
    "go",
    "git",
    "make",
    "docker",
    "pip",
    "uv",
    "swift",
    "zig",
    "gradle",
    "./gradlew",
    "mvn",
    "dotnet",
    "just",
    "gh",
    "kubectl",
    "terraform",
    "python",
    "python3",
];
/// Programs that report with 1 that there is nothing, or a difference.
const QUIET: &[&str] = &[
    "grep", "rg", "egrep", "fgrep", "zgrep", "diff", "cmp", "test", "[", "[[", "which", "pgrep",
    "command", "type",
];

pub fn is_shell(tool: &str) -> bool {
    matches!(
        tool.to_ascii_lowercase().as_str(),
        "bash" | "shell" | "local_shell" | "exec_command" | "shell_command" | "run_shell_command"
    )
}
/// Parts of a command line. Quotes keep their text together.
fn segments(command: &str) -> Vec<String> {
    let mut found = vec![String::new()];
    let (mut quote, mut chars) = (None, command.chars().peekable());
    while let Some(c) = chars.next() {
        let last = found.last_mut().unwrap();
        match (quote, c) {
            (None, '\'' | '"') => {
                quote = Some(c);
                last.push(c);
            }
            (Some(q), c) if q == c => {
                quote = None;
                last.push(c);
            }
            (_, '\\') => {
                last.push(c);
                last.extend(chars.next());
            }
            (None, '&') if last.ends_with('>') || chars.peek() == Some(&'>') => last.push(c),
            (None, '|' | ';' | '&' | '\n') => {
                while chars.next_if_eq(&c).is_some() {}
                found.push(String::new());
            }
            (_, c) => last.push(c),
        }
    }
    found
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}
/// The words of a part without variables, redirections and helpers before the program.
fn words(segment: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut skip = false;
    for w in segment.split_whitespace() {
        if std::mem::take(&mut skip) {
            continue;
        }
        let assignment = w.split_once('=').is_some_and(|(n, _)| {
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
        if out.is_empty()
            && (assignment
                || matches!(
                    w,
                    "sudo" | "time" | "env" | "exec" | "nice" | "!" | "(" | "{"
                ))
        {
            continue;
        }
        let redirect = w.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
        if redirect.starts_with(['>', '<']) {
            skip = matches!(redirect, ">" | ">>" | "<" | "<<" | "<<<");
            continue;
        }
        out.push(w.trim_matches(['\'', '"']).to_owned());
    }
    out
}
fn program(words: &[String]) -> &str {
    let name = words.first().map_or("", String::as_str);
    name.rsplit('/').next().unwrap_or(name)
}
/// The program, with what it does for those that do many things, and its other words.
fn family(segment: &str) -> (String, Vec<String>) {
    let words = words(segment);
    let mut name = program(&words).to_owned();
    let mut rest: Vec<String> = words.into_iter().skip(1).collect();
    if FAMILIES.contains(&name.as_str())
        && let Some(n) = rest.iter().position(|w| !w.starts_with(['-', '+']))
    {
        // `python -m pytest` and `npm run test`.
        let verb = rest.remove(n);
        name = format!("{name} {verb}");
        if matches!(verb.as_str(), "run" | "compose") && !rest.is_empty() {
            name = format!("{name} {}", rest.remove(0));
        }
    }
    (name, rest)
}
/// Whether a part of a command checks the work.
fn verifies(segment: &str) -> bool {
    // A text that is put into a variable does not run.
    let first = segment.split_whitespace().next().unwrap_or_default();
    if first.ends_with("='") || first.ends_with("=\"") {
        return false;
    }
    let (name, rest) = family(segment);
    if rest
        .iter()
        .any(|w| matches!(w.as_str(), "--help" | "--version" | "--no-run" | "-h"))
    {
        return false;
    }
    let (first, verb) = name.split_once(' ').unwrap_or((&name, ""));
    let verb = verb.strip_prefix("run ").unwrap_or(verb);
    match first {
        "cargo" => matches!(
            verb,
            "test" | "clippy" | "check" | "build" | "nextest" | "fmt"
        ),
        "npm" | "pnpm" | "yarn" | "bun" | "deno" | "just" | "uv" => {
            ["test", "build", "lint", "typecheck", "check", "pytest"]
                .iter()
                .any(|w| verb.starts_with(w))
        }
        "go" => matches!(verb, "test" | "vet" | "build"),
        "swift" | "zig" | "dotnet" | "gradle" | "./gradlew" | "mvn" => {
            matches!(verb, "test" | "build" | "check" | "verify")
        }
        "python" | "python3" => {
            rest.iter()
                .any(|w| matches!(w.as_str(), "pytest" | "unittest" | "mypy"))
                || matches!(verb, "pytest" | "unittest" | "mypy")
        }
        "make" => {
            verb.is_empty()
                || ["test", "check", "build", "lint", "all"]
                    .iter()
                    .any(|w| verb.starts_with(w))
        }
        "pytest" | "tsc" | "ruff" | "mypy" | "eslint" | "vitest" | "jest" | "xcodebuild"
        | "ctest" | "tox" | "shellcheck" => true,
        "npx" => rest.first().is_some_and(|w| {
            matches!(
                w.as_str(),
                "tsc" | "eslint" | "vitest" | "jest" | "playwright"
            )
        }),
        _ => false,
    }
}
/// The part that a command is about: the check in it, or the first that is no `cd`.
fn subject(command: &str) -> String {
    let all = segments(command);
    all.iter()
        .find(|s| verifies(s))
        .or_else(|| {
            all.iter().find(|s| {
                !matches!(
                    program(&words(s)),
                    "cd" | "export" | "set" | "echo" | "source" | "mkdir" | "sleep" | "true" | ""
                )
            })
        })
        .or(all.first())
        .cloned()
        .unwrap_or_default()
}
/// The first line of a command, short enough for a list.
pub fn label(command: &str, max: usize) -> String {
    let first = command.lines().next().unwrap_or_default().trim();
    let mut out: String = first.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut = out.chars().count() > max;
    if cut {
        out = out.chars().take(max).collect();
    }
    if cut || command.trim().lines().count() > 1 {
        out.push_str(" ...");
    }
    out.replace('`', "'")
}
/// A command, read once. Long sessions have thousands of them.
struct Parsed {
    /// The part that matters, such as the check or the program after `cd`.
    part: String,
    words: Vec<String>,
    family: String,
    rest: Vec<String>,
    verifies: bool,
}
impl Parsed {
    fn new(command: &str) -> Self {
        let part = subject(command);
        let (family, rest) = family(&part);
        Self {
            words: words(&part),
            verifies: verifies(&part),
            family,
            rest,
            part,
        }
    }
    /// The check in a command, for the list of what to run.
    fn check(&self) -> Option<String> {
        let kept: Vec<_> = self
            .part
            .split_whitespace()
            .take_while(|w| {
                let bare = w.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
                !bare.starts_with(['>', '<'])
            })
            .collect();
        self.verifies.then(|| label(&kept.join(" "), 110))
    }
    /// Whether this one, which worked, shows that an earlier one was fixed.
    fn covers(&self, earlier: &Self) -> bool {
        self.words == earlier.words
            // A run of everything also covers a part of it.
            || self.verifies
                && self.family == earlier.family
                && self.rest.iter().all(|w| earlier.rest.contains(w))
    }
}
/// Failures of the agent with its own tools, which say nothing about the work.
fn slip(why: &str) -> bool {
    [
        "<tool_use_error>",
        "tool_use_error",
        "File has not been read yet",
        "String to replace not found",
        "InputValidationError",
        "Concurrent subagent limit",
        "Request interrupted by user",
        "Cancelled: parallel tool call",
        "Blocked: sleep",
    ]
    .iter()
    .any(|m| why.contains(m))
}
fn harmless(command: &str, code: Option<i64>, why: &str) -> bool {
    // Ended by the user or the agent.
    if matches!(code, Some(130 | 143)) {
        return true;
    }
    if code != Some(1) {
        return false;
    }
    let all = segments(command);
    let quiet = |s: &String| QUIET.contains(&program(&words(s)));
    let loud = ["error", "No such", "denied", "invalid", "not found"];
    all.last().is_some_and(quiet) && !loud.iter().any(|m| why.contains(m))
        || all.iter().any(quiet)
            && why
                .trim()
                .trim_start_matches("Exit code 1")
                .trim()
                .is_empty()
}

/// Sorts the commands of a session, which have to be in order.
pub fn outcome(calls: &[Signal]) -> Outcome {
    let mut out = Outcome::default();
    let mut found: Vec<(DeadEnd, Parsed, bool)> = vec![];
    for c in calls {
        let command = c.body.as_deref().unwrap_or_default();
        let tool = c.tool.as_deref().unwrap_or("tool");
        let shell = is_shell(tool);
        let why = c.detail.as_deref().unwrap_or_default();
        let parsed = shell.then(|| Parsed::new(command));
        let check = parsed.as_ref().and_then(Parsed::check);
        // Other commands that ended well may only have shown a text about errors.
        let hidden = c.detail.is_some() && (!shell || check.is_some());
        let failed = c.ok == Some(false) || hidden;
        if let Some(check) = check {
            out.checks.retain(|(_, known, _)| *known != check);
            out.checks.insert(0, (c.ts, check, !failed));
        }
        if !failed {
            if c.ok == Some(true) && shell {
                let now = parsed.as_ref().expect("it is a command");
                for (end, before, fixed) in &mut found {
                    *fixed |= end.shell && now.covers(before);
                }
                let part = &now.part;
                let undo = [
                    "git checkout -- ",
                    "git restore ",
                    "git reset --hard",
                    "git revert ",
                    "git stash",
                ];
                let back = [
                    "git stash list",
                    "git stash show",
                    "git stash pop",
                    "git stash apply",
                    "git restore --staged",
                ];
                if undo.iter().any(|u| part.starts_with(u))
                    && !back.iter().any(|b| part.starts_with(b))
                {
                    let part = label(part, 100);
                    out.reverted.retain(|(_, known)| *known != part);
                    out.reverted.push((c.ts, part));
                }
            }
            continue;
        }
        if slip(why) || shell && harmless(command, c.code, why) {
            continue;
        }
        let name = if shell {
            command.to_owned()
        } else {
            format!("{tool} {command}")
        };
        let end = DeadEnd {
            command: name,
            why: why.to_owned(),
            times: 1,
            ts: c.ts,
            blob: c.blob.clone(),
            code: c.code,
            shell,
        };
        if why.contains("The user doesn't want to proceed") || why.contains("rejected by user") {
            out.refused.push(end);
            continue;
        }
        let parsed = parsed.unwrap_or_else(|| Parsed::new(&end.command));
        // It is open again if it fails after it had worked.
        let known = found
            .iter()
            .position(|(e, p, _)| e.shell == shell && p.words == parsed.words);
        let times = known.map_or(0, |n| found.remove(n).0.times) + 1;
        found.push((DeadEnd { times, ..end }, parsed, false));
    }
    for (end, _, fixed) in found.into_iter().rev() {
        if fixed {
            out.fixed.push(end);
        } else {
            out.open.push(end);
        }
    }
    // Checks first, then other commands, then the rest.
    out.open
        .sort_by_key(|e| (!e.shell, !segments(&e.command).iter().any(|s| verifies(s))));
    out.refused.reverse();
    out.reverted.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use hub_store::Kind;
    fn run(commands: &[(&str, Option<i64>, &str)]) -> Outcome {
        let calls: Vec<_> = commands
            .iter()
            .enumerate()
            .map(|(n, (command, code, why))| Signal {
                tool: Some("Bash".into()),
                body: Some(command.to_string()),
                ok: Some(code.unwrap_or(0) == 0),
                code: *code,
                detail: (!why.is_empty() || code.unwrap_or(0) != 0).then(|| why.to_string()),
                ..Signal::new(n as i64, Kind::Call)
            })
            .collect();
        outcome(&calls)
    }
    fn open(o: &Outcome) -> Vec<&str> {
        o.open.iter().map(|e| e.command.as_str()).collect()
    }
    #[test]
    fn only_what_nobody_fixed_is_open() {
        let o = run(&[
            ("cargo test -p a one", Some(101), "one failed"),
            ("cd x && cargo clippy 2>&1 | tail -3", Some(101), "error"),
            ("RUST_LOG=x cargo clippy --all | tail", Some(0), ""),
            ("cargo clippy", Some(0), ""),
            ("python3 fix.py", Some(1), "Traceback"),
            ("python3 fix.py", Some(1), "KeyError"),
            ("cargo test -p b", Some(0), ""),
        ]);
        assert_eq!(open(&o), ["cargo test -p a one", "python3 fix.py"]);
        assert_eq!((o.open[1].times, o.open[1].why.as_str()), (2, "KeyError"));
        assert_eq!(o.fixed.len(), 1);
        // A run of all tests covers the one.
        let o = run(&[
            ("cargo test -p a one", Some(101), "one failed"),
            ("cargo test", Some(0), ""),
        ]);
        assert!(o.open.is_empty() && o.fixed.len() == 1);
        // It worked, and then no longer.
        let o = run(&[
            ("make test", Some(2), "a"),
            ("make test", Some(0), ""),
            ("make test", Some(2), "b"),
        ]);
        assert_eq!((o.open.len(), o.open[0].times, o.fixed.len()), (1, 2, 0));
        assert_eq!(o.checks, [(2, "make test".into(), false)]);
    }
    #[test]
    fn nothing_found_is_no_failure() {
        let o = run(&[
            ("grep -rn foo src", Some(1), "Exit code 1"),
            ("ls | grep x", Some(1), ""),
            ("cd a && git diff | grep '|| x'", Some(1), ""),
            ("sleep 100", Some(143), "terminated"),
            ("cat x", None, "<tool_use_error>File has not been read yet"),
            ("grep foo missing", Some(2), "grep: missing: No such file"),
        ]);
        assert_eq!(open(&o), ["grep foo missing"]);
    }
    #[test]
    fn hidden_failures_and_reverted_work() {
        let o = run(&[
            ("cargo test | tail -4", Some(0), "test result: FAILED"),
            ("cat book.md | head", Some(0), "error[E0277]: an example"),
            ("git checkout -- src/a.rs", Some(0), ""),
            ("git checkout -- src/a.rs", Some(0), ""),
            ("git stash list", Some(0), ""),
        ]);
        assert_eq!(open(&o), ["cargo test | tail -4"]);
        assert_eq!(o.reverted, [(3, "git checkout -- src/a.rs".into())]);
        assert_eq!(o.checks[0].1, "cargo test");
    }
    #[test]
    fn labels() {
        assert_eq!(label("a  b\nc", 9), "a b ...");
        assert_eq!(label("abcdef", 3), "abc ...");
        assert_eq!(
            segments("a 'x | y' && b 2>&1 | c; d &"),
            ["a 'x | y'", "b 2>&1", "c", "d"]
        );
        for (line, yes) in [
            ("npm run test:unit", true),
            ("npm install", false),
            ("python -m pytest -q", true),
            ("cargo test --no-run", false),
            ("git status", false),
            ("a=' cargo test '; $a", false),
        ] {
            assert_eq!(Parsed::new(line).check().is_some(), yes, "{line}");
        }
    }
}
