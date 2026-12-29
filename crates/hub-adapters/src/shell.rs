//! Finds files that a shell command changes. Understands the usual commands and no
//! more: whatever depends on a variable, a pattern or a script stays unknown.
use crate::events::{Edit, patch};
use regex::Regex;
use std::{
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

#[derive(Debug, PartialEq, Clone)]
enum Token {
    Word(String),
    /// A word that the shell expands, whose value is unknown.
    Unknown,
    /// `>` or `>>`
    Write,
    /// Ends a command. `|`, `&&`, `;`, a newline or a bracket.
    End(char),
    /// Text for the standard input of the command.
    Document(String),
}

pub fn edits(command: &str, cwd: Option<&Path>) -> Vec<Edit> {
    // Longer ones are programs in a document, which this cannot follow anyway.
    if command.len() > 256 * 1024 {
        return vec![];
    }
    let mut found = Found {
        dir: cwd.map(Path::to_owned),
        edits: vec![],
    };
    let mut words: Vec<Option<String>> = vec![];
    let (mut target, mut documents) = (false, vec![]);
    // Folders inside brackets do not apply after them.
    let mut outer = vec![];
    for token in tokens(command).into_iter().chain([Token::End(';')]) {
        match token {
            Token::Write => target = true,
            Token::Word(w) if std::mem::take(&mut target) => found.add(&w),
            Token::Unknown if std::mem::take(&mut target) => {}
            Token::Word(w) => words.push(Some(w)),
            Token::Unknown => words.push(None),
            Token::Document(text) => documents.push(text),
            Token::End(c) => {
                found.command(&words, &documents);
                words.clear();
                documents.clear();
                target = false;
                match c {
                    '(' => outer.push(found.dir.clone()),
                    ')' => {
                        if let Some(dir) = outer.pop() {
                            found.dir = dir;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    found.edits
}

struct Found {
    /// Unknown after a change to a folder that is not written out.
    dir: Option<PathBuf>,
    edits: Vec<Edit>,
}
impl Found {
    fn resolve(&self, path: &str) -> Option<PathBuf> {
        let expanded = match path.strip_prefix("~/") {
            Some(rest) => PathBuf::from(std::env::var_os("HOME")?).join(rest),
            None => path.into(),
        };
        let path = if expanded.is_absolute() {
            expanded
        } else {
            self.dir.as_ref()?.join(expanded)
        };
        let mut plain = PathBuf::new();
        for part in path.components() {
            match part {
                Component::ParentDir => {
                    plain.pop();
                }
                Component::CurDir => {}
                part => plain.push(part),
            }
        }
        Some(plain)
    }
    fn push(&mut self, mut edit: Edit) {
        let Some(path) = edit.path.to_str().and_then(|p| self.resolve(p)) else {
            return;
        };
        if path.starts_with("/dev") || path.starts_with("/proc") {
            return;
        }
        edit.path = path;
        if !self.edits.contains(&edit) && self.edits.len() < 64 {
            self.edits.push(edit);
        }
    }
    fn add(&mut self, path: &str) {
        // Patterns, variables and pieces of other languages are no names.
        let odd = |c: char| c.is_control() || "*?$`{}<>|\"';=".contains(c);
        if !path.is_empty() && !path.contains(odd) && path != "-" {
            self.push(Edit {
                path: path.into(),
                lines: None,
            });
        }
    }
    fn command(&mut self, words: &[Option<String>], documents: &[String]) {
        // Prefixes that run another command.
        let mut words = words;
        while let Some(first) = words.first() {
            let skip = match first.as_deref() {
                Some(
                    "sudo" | "env" | "command" | "time" | "nohup" | "exec" | "then" | "do" | "else"
                    | "{" | "!",
                ) => true,
                Some(w) => w.split_once('=').is_some_and(|(name, _)| {
                    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                }),
                None => false,
            };
            if !skip {
                break;
            }
            words = &words[1..];
        }
        let Some((Some(program), args)) = words.split_first() else {
            return;
        };
        let program = program.rsplit('/').next().unwrap_or_default();
        let known = || args.iter().flatten().map(String::as_str);
        // Without options. An unknown word may be an operand, so positions count it.
        let operands: Vec<Option<&str>> = args
            .iter()
            .map(Option::as_deref)
            .filter(|a| a.is_none_or(|a| !a.starts_with('-') || a == "-"))
            .collect();
        match program {
            "cd" | "pushd" => {
                self.dir = match operands.first() {
                    None => std::env::var_os("HOME").map(PathBuf::from),
                    Some(None) | Some(Some("-")) => None,
                    Some(Some(path)) => self.resolve(path),
                };
            }
            "tee" | "touch" | "rm" | "unlink" | "truncate" => {
                let skip = usize::from(program == "truncate" && known().any(|a| a == "-s"));
                for path in operands.iter().skip(skip).flatten() {
                    self.add(path);
                }
            }
            "mv" | "cp" | "ln" | "install" => {
                let Some((Some(target), sources)) = operands.split_last() else {
                    return;
                };
                if program == "mv" {
                    for source in sources.iter().flatten() {
                        self.add(source);
                    }
                }
                let folder = target.ends_with('/')
                    || sources.len() > 1
                    || self.resolve(target).is_some_and(|t| t.is_dir());
                if folder {
                    for source in sources.iter().flatten() {
                        if let Some(name) = Path::new(source).file_name().and_then(|n| n.to_str()) {
                            self.add(&format!("{}/{name}", target.trim_end_matches('/')));
                        }
                    }
                } else {
                    self.add(target);
                }
            }
            "sed" | "gsed" | "perl" | "ruby" => self.in_place(program, args),
            "git" => {
                let mut rest = operands.iter();
                match rest.next() {
                    Some(Some("mv" | "rm")) if !known().any(|a| a == "-C") => {
                        for path in rest.flatten() {
                            self.add(path);
                        }
                    }
                    Some(Some("apply")) => self.patches(documents),
                    _ => {}
                }
            }
            "patch" | "apply_patch" | "applypatch" => {
                self.patches(documents);
                self.patches(&known().map(String::from).collect::<Vec<_>>());
            }
            "python" | "python3" | "node" | "uv" => {
                for text in documents {
                    self.script(text);
                }
                if let Some(at) = known().position(|a| a == "-c" || a == "-e")
                    && let Some(text) = known().nth(at + 1)
                {
                    self.script(text);
                }
            }
            "bash" | "sh" | "zsh" => {
                let inner = known()
                    .position(|a| a.starts_with('-') && !a.starts_with("--") && a.ends_with('c'))
                    .and_then(|at| known().nth(at + 1));
                for text in inner
                    .into_iter()
                    .chain(documents.iter().map(String::as_str))
                {
                    for edit in edits(text, self.dir.as_deref()) {
                        self.push(edit);
                    }
                }
            }
            _ => {}
        }
    }
    fn patches(&mut self, texts: &[String]) {
        for text in texts {
            for edit in patch(text) {
                self.push(edit);
            }
        }
    }
    /// `sed -i EXPR FILE...` and the like. The first operand is the program unless an
    /// option gives it.
    fn in_place(&mut self, program: &str, args: &[Option<String>]) {
        let sed = program.ends_with("sed");
        let (mut active, mut scripted) = (false, false);
        let mut files = vec![];
        let mut args = args.iter().peekable();
        while let Some(arg) = args.next() {
            let Some(arg) = arg.as_deref() else {
                files.push(None);
                continue;
            };
            if !arg.starts_with('-') || arg == "-" {
                files.push(Some(arg));
                continue;
            }
            let short = !arg.starts_with("--");
            if arg.starts_with("--in-place")
                || short
                    && arg.contains('i')
                    && (!sed || arg.starts_with("-i") || arg.ends_with('i'))
            {
                active = true;
                // BSD sed takes the suffix as a word of its own, usually an empty one.
                if sed
                    && arg.ends_with('i')
                    && args.peek().is_some_and(|a| a.as_deref() == Some(""))
                {
                    args.next();
                }
            }
            if arg.starts_with("--expression") || short && arg.ends_with(['e', 'f']) {
                scripted = true;
                if !arg.contains('=') {
                    args.next();
                }
            }
        }
        if active {
            for path in files.into_iter().skip(usize::from(!scripted)).flatten() {
                self.add(path);
            }
        }
    }
    /// Files that a small script opens for writing under a written-out name.
    fn script(&mut self, text: &str) {
        static NAMES: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r#"(?:^|[;\n(,\s])(\w+)\s*=\s*(?:pathlib\.)?(?:Path\()?\s*['"]([^'"\n]+)['"]"#,
            )
            .unwrap()
        });
        static WRITES: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"open\(\s*(?:['"]([^'"\n]+)['"]|(\w+))\s*,\s*(?:mode\s*=\s*)?['"][rb]?[wax+]|Path\(\s*(?:['"]([^'"\n]+)['"]|(\w+))\s*\)\.write_(?:text|bytes)|(\w+)\.write_(?:text|bytes)\(|writeFileSync\(\s*(?:['"]([^'"\n]+)['"]|(\w+))"#).unwrap()
        });
        // A name can stand for several files, one after another.
        let names: Vec<(usize, &str, &str)> = NAMES
            .captures_iter(text)
            .map(|c| {
                let (_, [name, path]) = c.extract();
                (c.get(0).unwrap().start(), name, path)
            })
            .collect();
        for c in WRITES.captures_iter(text) {
            let at = c.get(0).unwrap().start();
            let group = |i: usize| c.get(i).map(|m| m.as_str());
            if let Some(path) = group(1).or(group(3)).or(group(6)) {
                self.add(path);
            } else if let Some(name) = group(2).or(group(4)).or(group(5)).or(group(7)) {
                let path = names
                    .iter()
                    .rev()
                    .find(|(start, n, _)| *start <= at && *n == name);
                if let Some((_, _, path)) = path {
                    self.add(path);
                }
            }
        }
    }
}

/// The end of a `$(...)` whose content starts at `i`. Quotes in it are its own.
fn substitution(chars: &[char], mut i: usize) -> usize {
    let mut depth = 1;
    while let Some(&c) = chars.get(i) {
        i += 1;
        match c {
            '\\' => i += 1,
            '\'' => {
                while chars.get(i).is_some_and(|c| *c != '\'') {
                    i += 1;
                }
                i += 1;
            }
            '"' => {
                while let Some(&c) = chars.get(i) {
                    i += 1;
                    match c {
                        '"' => break,
                        '\\' => i += 1,
                        '$' if chars.get(i) == Some(&'(') => i = substitution(chars, i + 1),
                        _ => {}
                    }
                }
            }
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
    }
    i
}
fn tokens(text: &str) -> Vec<Token> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = vec![];
    // The word so far, and whether the shell expands a part of it.
    let mut word: Option<(String, bool)> = None;
    let mut pending: Vec<(String, bool)> = vec![];
    let mut i = 0;
    let flush = |word: &mut Option<(String, bool)>, out: &mut Vec<Token>| {
        if let Some((text, unknown)) = word.take() {
            out.push(if unknown {
                Token::Unknown
            } else {
                Token::Word(text)
            });
        }
    };
    while let Some(&c) = chars.get(i) {
        let next = chars.get(i + 1).copied();
        i += 1;
        match c {
            '\\' => {
                if let Some(n) = next {
                    i += 1;
                    if n != '\n' {
                        word.get_or_insert_default().0.push(n);
                    }
                }
            }
            '\'' => {
                let w = word.get_or_insert_default();
                while let Some(&c) = chars.get(i) {
                    i += 1;
                    if c == '\'' {
                        break;
                    }
                    w.0.push(c);
                }
            }
            '"' => {
                let w = word.get_or_insert_default();
                while let Some(&c) = chars.get(i) {
                    i += 1;
                    match c {
                        '"' => break,
                        '\\' if matches!(chars.get(i), Some('"' | '\\' | '$' | '`' | '\n')) => {
                            w.0.push(chars[i]);
                            i += 1;
                        }
                        '$' if chars.get(i) == Some(&'(') => {
                            w.1 = true;
                            i = substitution(&chars, i + 1);
                        }
                        '`' => {
                            w.1 = true;
                            while chars.get(i).is_some_and(|c| *c != '`') {
                                i += 1;
                            }
                            i += 1;
                        }
                        '$' => w.1 = true,
                        c => w.0.push(c),
                    }
                }
            }
            '$' if next == Some('(') => {
                // Its commands can change files too. That stays unknown.
                word.get_or_insert_default().1 = true;
                i = substitution(&chars, i + 1);
            }
            '`' => {
                word.get_or_insert_default().1 = true;
                while chars.get(i).is_some_and(|c| *c != '`') {
                    i += 1;
                }
                i += 1;
            }
            '$' => word.get_or_insert_default().1 = true,
            '#' if word.is_none() => {
                while chars.get(i).is_some_and(|c| *c != '\n') {
                    i += 1;
                }
            }
            '<' if next == Some('<') && chars.get(i + 1) != Some(&'<') => {
                flush(&mut word, &mut out);
                i += 1;
                let tabs = chars.get(i) == Some(&'-');
                i += usize::from(tabs);
                while chars.get(i).is_some_and(|c| *c == ' ') {
                    i += 1;
                }
                let mut end = String::new();
                while let Some(&c) = chars.get(i) {
                    if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '>' | '<' | ')') {
                        break;
                    }
                    if !matches!(c, '\'' | '"' | '\\') {
                        end.push(c);
                    }
                    i += 1;
                }
                if !end.is_empty() {
                    pending.push((end, tabs));
                }
            }
            '<' => {
                flush(&mut word, &mut out);
                // Its operand is only read. `<<<` and `<(` need no more either.
                while matches!(chars.get(i), Some('<' | ' ' | '&')) {
                    i += 1;
                }
                while chars.get(i).is_some_and(|c| {
                    !c.is_whitespace() && !matches!(c, ';' | '&' | '|' | ')' | '\'' | '"')
                }) {
                    i += 1;
                }
            }
            '>' => {
                // The number of a descriptor belongs to the redirection.
                if word
                    .as_ref()
                    .is_some_and(|(w, _)| w.bytes().all(|b| b.is_ascii_digit()))
                {
                    word = None;
                }
                flush(&mut word, &mut out);
                while matches!(chars.get(i), Some('>' | '|')) {
                    i += 1;
                }
                if chars.get(i) == Some(&'&') {
                    i += 1;
                    if chars
                        .get(i)
                        .is_some_and(|c| c.is_ascii_digit() || *c == '-')
                    {
                        i += 1;
                        continue;
                    }
                }
                out.push(Token::Write);
            }
            '&' if next == Some('>') => {}
            '\n' => {
                flush(&mut word, &mut out);
                for (end, tabs) in std::mem::take(&mut pending) {
                    let mut body = String::new();
                    while i < chars.len() {
                        let stop = chars[i..]
                            .iter()
                            .position(|c| *c == '\n')
                            .map_or(chars.len(), |n| i + n);
                        let line: String = chars[i..stop].iter().collect();
                        i = (stop + 1).min(chars.len());
                        let bare = if tabs {
                            line.trim_start_matches('\t')
                        } else {
                            &line
                        };
                        if bare == end {
                            break;
                        }
                        body.push_str(bare);
                        body.push('\n');
                        if stop == chars.len() {
                            break;
                        }
                    }
                    out.push(Token::Document(body));
                }
                out.push(Token::End(';'));
            }
            ';' | '|' | '&' | '(' | ')' => {
                flush(&mut word, &mut out);
                // A document arrives after the line, for the command before a pipe.
                if pending.is_empty() || c != '|' {
                    out.push(Token::End(c));
                } else {
                    out.push(Token::End('|'));
                }
            }
            c if c.is_whitespace() => flush(&mut word, &mut out),
            c => word.get_or_insert_default().0.push(c),
        }
    }
    flush(&mut word, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn paths(command: &str) -> Vec<String> {
        edits(command, Some(Path::new("/p")))
            .into_iter()
            .map(|e| e.path.to_str().unwrap().to_owned())
            .collect()
    }
    #[test]
    fn usual_commands() {
        for (command, expected) in [
            ("ls -la; cat a.txt | grep x", &[][..]),
            ("echo hi > a.txt 2>/dev/null", &["/p/a.txt"]),
            ("make 2>&1 | tee -a log.txt", &["/p/log.txt"]),
            (
                "cd sub && echo x >> b && cd .. && touch c",
                &["/p/sub/b", "/p/c"],
            ),
            ("(cd sub; touch a); touch b", &["/p/sub/a", "/p/b"]),
            ("cd \"$DIR\" && touch a; touch /q/b", &["/q/b"]),
            ("sed -i '' 's/a/b/' x.rs y.rs", &["/p/x.rs", "/p/y.rs"]),
            ("sed -i.bak -e 's/a/b/' x.rs", &["/p/x.rs"]),
            ("sed -n '1,5p' x.rs", &[]),
            ("perl -pi -e 's/a/b/' x.rs", &["/p/x.rs"]),
            (
                "mv a.rs b.rs && cp b.rs dir/",
                &["/p/a.rs", "/p/b.rs", "/p/dir/b.rs"],
            ),
            ("rm -rf target/x 'my file'", &["/p/target/x", "/p/my file"]),
            (
                "git mv old.rs new.rs; git rm gone.rs",
                &["/p/old.rs", "/p/new.rs", "/p/gone.rs"],
            ),
            ("FOO=1 env touch a; rm *.tmp", &["/p/a"]),
            (
                "cat <<'E' > new.md\n> not a file\nE\ntouch z",
                &["/p/new.md", "/p/z"],
            ),
            ("bash -lc 'echo x > in.txt'", &["/p/in.txt"]),
            ("echo 'a > b' \"c > d\" # > e", &[]),
            ("diff <(sort a) <(sort b)", &[]),
            (
                "n=\"$(gh api \"q=created:>2026-06-01 x\" --jq '.a > 1')\"; touch a",
                &["/p/a"],
            ),
            ("echo `date > x`; echo \"`date > y`\" > z", &["/p/z"]),
            ("touch $S/wait.sh '$S/x' {a,b}; rm $(ls (a) > c)", &[]),
            ("test 1 -gt 0 && echo $((1 > 0))", &[]),
        ] {
            assert_eq!(paths(command), expected, "{command}");
        }
    }
    #[test]
    fn scripts_and_patches() {
        let script = "python3 - <<'E'\np='src/a.rs'; s=open(p).read()\nopen(p,'w').write(s)\nfrom pathlib import Path\nPath(\"b.rs\").write_text('x')\nopen('c.rs')\nq = Path('d.rs')\nq.write_text('')\nE";
        assert_eq!(paths(script), ["/p/src/a.rs", "/p/b.rs", "/p/d.rs"]);
        let patch = "cd r && git apply <<'E'\n--- a/x.rs\n+++ b/x.rs\n@@ -1 +1,2 @@\n+y\nE";
        assert_eq!(
            edits(patch, Some(Path::new("/p"))),
            [Edit {
                path: "/p/r/x.rs".into(),
                lines: Some((1, 2))
            }]
        );
        let patch =
            "apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: n.rs\n+x\n*** End Patch\nEOF";
        assert_eq!(paths(patch), ["/p/n.rs"]);
    }
    #[test]
    fn odd_input_ends() {
        for text in [
            "", "'", "\"$(", "<<", "cat <<E", ">", "a >", "$(", "\\", "((((", "sed -i",
        ] {
            edits(text, None);
        }
        assert!(edits("touch relative", None).is_empty());
    }
}
