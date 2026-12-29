//! The commands of the workspace and the line where they are typed.
use crate::{input::Key, layout::Split};
use anyhow::{Result, bail, ensure};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// An agent with its options, like after `ah`.
    Start(Vec<String>),
    Split(Option<Split>, Vec<String>),
    Zoom,
    Handoff(Vec<String>),
    Rotate,
    Hide,
    Close,
    Kill,
    Telemetry,
    Auth,
    Skills,
    Notices,
    Help,
    Quit,
}
/// Names, arguments and explanations, in the order of the list.
const COMMANDS: &[(&str, &str, &str)] = &[
    ("split", "[agent]", "open a pane where there is more room"),
    ("vsplit", "[agent]", "open a pane on the right"),
    ("hsplit", "[agent]", "open a pane below"),
    ("zoom", "", "show only this pane, or all again"),
    (
        "handoff",
        "agent [goal]",
        "let another agent continue this work",
    ),
    ("rotate", "", "continue in a new agent of the same kind"),
    ("hide", "", "take the pane away and keep the agent"),
    ("close", "", "end this agent"),
    ("kill", "", "end this agent and all its processes at once"),
    ("telemetry", "", "tools, tokens and memory of all agents"),
    ("auth", "", "accounts of the agents"),
    ("skills", "", "skills that the agents see"),
    ("notices", "", "what the workspace reported"),
    ("help", "", "keys and commands"),
    ("quit", "", "end all agents and leave"),
];

/// Splits a line like a shell, without any of its expansions.
fn words(text: &str) -> Result<Vec<String>> {
    let (mut out, mut word, mut quote) = (vec![], None::<String>, None);
    let mut rest = text.chars();
    while let Some(c) = rest.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (Some('"') | None, '\\') => {
                let next = rest.next();
                ensure!(next.is_some(), "the line ends with a backslash");
                word.get_or_insert_default().extend(next);
            }
            (None, c) if c.is_whitespace() => out.extend(word.take()),
            (_, c) => word.get_or_insert_default().push(c),
        }
    }
    ensure!(quote.is_none(), "a quotation mark is not closed");
    out.extend(word);
    Ok(out)
}
pub fn parse(line: &str, agents: &[(String, bool)]) -> Result<Option<Command>> {
    let mut words = words(line.trim().trim_start_matches('/'))?;
    if words.is_empty() {
        return Ok(None);
    }
    let known = |name: &str| agents.iter().any(|(n, _)| n == name);
    if known(&words[0]) {
        return Ok(Some(Command::Start(words)));
    }
    let name = words.remove(0);
    let command = match name.as_str() {
        "split" | "vsplit" | "hsplit" => {
            if let Some(agent) = words.first_mut() {
                *agent = agent.trim_start_matches('/').into();
                ensure!(known(agent), "there is no agent {agent}");
            }
            let how = match name.as_str() {
                "vsplit" => Some(Split::Beside),
                "hsplit" => Some(Split::Below),
                _ => None,
            };
            return Ok(Some(Command::Split(how, words)));
        }
        "handoff" => {
            if let Some(agent) = words.first_mut() {
                *agent = agent.trim_start_matches('/').into();
            }
            return Ok(Some(Command::Handoff(words)));
        }
        "zoom" => Command::Zoom,
        "rotate" => Command::Rotate,
        "hide" => Command::Hide,
        "close" => Command::Close,
        "kill" => Command::Kill,
        "telemetry" => Command::Telemetry,
        "auth" => Command::Auth,
        "skills" => Command::Skills,
        "notices" => Command::Notices,
        "help" => Command::Help,
        "quit" | "exit" => Command::Quit,
        #[cfg(debug_assertions)]
        "panic" => panic!("a test asked for this"),
        _ => bail!("there is no command /{name}. /help lists all of them"),
    };
    ensure!(words.is_empty(), "/{name} takes no arguments");
    Ok(Some(command))
}

/// A line that completes a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub text: String,
    pub arguments: String,
    pub about: String,
    pub usable: bool,
}
/// What the text can become.
pub fn choices(text: &str, agents: &[(String, bool)]) -> Vec<Choice> {
    let text = text.trim_start_matches('/');
    let agent = |before: &str, (name, installed): &(String, bool)| Choice {
        text: format!("{before}{name}"),
        arguments: "[options]".into(),
        about: match installed {
            true => format!("start {name}"),
            false => "not installed".into(),
        },
        usable: *installed,
    };
    if let Some((command, rest)) = text.split_once(' ') {
        // The second word of some commands is an agent.
        if !matches!(command, "split" | "vsplit" | "hsplit" | "handoff") || rest.contains(' ') {
            return vec![];
        }
        let fitting = agents.iter().filter(|(n, _)| n.starts_with(rest));
        return fitting
            .map(|a| Choice {
                arguments: String::new(),
                about: if a.1 {
                    String::new()
                } else {
                    "not installed".into()
                },
                ..agent(&format!("{command} "), a)
            })
            .collect();
    }
    let commands = COMMANDS.iter().map(|(name, arguments, about)| Choice {
        text: (*name).into(),
        arguments: (*arguments).into(),
        about: (*about).into(),
        usable: true,
    });
    let all = agents.iter().map(|a| agent("", a)).chain(commands);
    all.filter(|c| c.text.starts_with(text)).collect()
}

/// The command line at the bottom.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    /// Position of the cursor in bytes.
    pub at: usize,
    pub chosen: Option<usize>,
    /// How far back the text was taken from the history.
    past: usize,
}
pub enum Next {
    Edit,
    Cancel,
    Run(String),
}
impl Line {
    pub fn with(text: &str) -> Self {
        Self {
            text: text.into(),
            at: text.len(),
            ..Default::default()
        }
    }
    pub fn insert(&mut self, text: &str) {
        let text: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        self.text.insert_str(self.at, &text);
        self.at += text.len();
        self.chosen = None;
    }
    fn before(&self) -> usize {
        self.text[..self.at]
            .char_indices()
            .last()
            .map_or(0, |(n, _)| n)
    }
    fn after(&self) -> usize {
        let mut next = self.text[self.at..].char_indices().skip(1);
        next.next().map_or(self.text.len(), |(n, _)| self.at + n)
    }
    pub fn key(&mut self, key: Key, agents: &[(String, bool)], history: &[String]) -> Next {
        let all = choices(&self.text, agents);
        let chosen = self.chosen.and_then(|n| all.get(n));
        match key {
            Key::Char('/') if self.text.is_empty() => {}
            Key::Char(c) => self.insert(c.encode_utf8(&mut [0; 4])),
            Key::Esc | Key::Ctrl('c') => return Next::Cancel,
            Key::Ctrl('d') if self.text.is_empty() => return Next::Cancel,
            Key::Enter => {
                // What is typed counts, unless an entry was chosen or is the only one.
                let text = match (chosen, &all[..]) {
                    (Some(c), _) => c.text.clone(),
                    (None, [only]) if !self.text.trim_start_matches('/').is_empty() => {
                        only.text.clone()
                    }
                    _ => self.text.clone(),
                };
                return Next::Run(text);
            }
            Key::Tab | Key::BackTab => {
                if let Some(c) = chosen.or(all.first()) {
                    *self = Self::with(&format!("{} ", c.text));
                }
            }
            Key::Down if !all.is_empty() => {
                self.chosen = Some(self.chosen.map_or(0, |n| (n + 1) % all.len()));
            }
            Key::Up if self.chosen.is_some() => {
                self.chosen = self.chosen.and_then(|n| n.checked_sub(1));
            }
            Key::Up if self.past < history.len() => {
                let past = self.past + 1;
                *self = Self::with(&history[history.len() - past]);
                self.past = past;
            }
            Key::Backspace => {
                let start = self.before();
                self.text.drain(start..self.at);
                (self.at, self.chosen) = (start, None);
            }
            Key::Delete => {
                let end = self.after();
                self.text.drain(self.at..end);
                self.chosen = None;
            }
            Key::Left => self.at = self.before(),
            Key::Right => self.at = self.after(),
            Key::Home | Key::Ctrl('a') => self.at = 0,
            Key::End | Key::Ctrl('e') => self.at = self.text.len(),
            Key::Ctrl('u') => *self = Self::default(),
            Key::Ctrl('w') => {
                let kept = self.text[..self.at].trim_end();
                let start = kept.rfind(' ').map_or(0, |n| n + 1);
                self.text.drain(start..self.at);
                (self.at, self.chosen) = (start, None);
            }
            _ => {}
        }
        Next::Edit
    }
}
pub fn help(prefix: &str, agents: &[(String, bool)]) -> String {
    let mut out = format!(
        "Press {prefix} and then one of these keys.\n\n\
         \x20 /             type a command\n\
         \x20 arrows, 1-9   go to a pane or an agent, Tab to the next one\n\
         \x20 v  s          open a pane on the right or below\n\
         \x20 z             show only this pane, or all again\n\
         \x20 h             let another agent continue this work\n\
         \x20 r             continue in a new agent of the same kind\n\
         \x20 x             end this agent\n\
         \x20 PgUp PgDn     scroll, also with the wheel\n\
         \x20 q             end all agents and leave\n\
         \x20 {prefix:<13} send {prefix} to the agent\n\n\
         All other keys go to the agent.\n\nCommands\n\n"
    );
    for (name, installed) in agents {
        let note = if *installed { "" } else { " (not installed)" };
        out.push_str(&format!(
            "  /{:<22} start {name}{note}\n",
            format!("{name} [options]")
        ));
    }
    for (name, arguments, about) in COMMANDS {
        out.push_str(&format!(
            "  /{:<22} {about}\n",
            format!("{name} {arguments}")
        ));
    }
    out.push_str(
        "\nOptions of ah, such as --auth api, --profile NAME, --clone and --no-sandbox, can\n\
         follow an agent. Everything else goes to the agent itself.\n\n\
         To select text with the mouse, hold Option in iTerm2 and Shift in most other\n\
         terminals. In Terminal, press Cmd+R to turn mouse reporting off and on.\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn agents() -> Vec<(String, bool)> {
        [("claude", true), ("codex", true), ("gemini", false)]
            .map(|(n, i)| (n.into(), i))
            .to_vec()
    }
    #[test]
    fn commands_and_agents() {
        let of = |text: &str| parse(text, &agents()).map_err(|e| e.to_string());
        let start = |w: &[&str]| w.iter().map(|w| (*w).into()).collect::<Vec<String>>();
        assert_eq!(
            of("/claude --auth api \"fix it\" 'a \"b' c\\ d"),
            Ok(Some(Command::Start(start(&[
                "claude", "--auth", "api", "fix it", "a \"b", "c d"
            ]))))
        );
        assert_eq!(of("codex"), Ok(Some(Command::Start(start(&["codex"])))));
        assert_eq!(
            of("/vsplit /codex -m x"),
            Ok(Some(Command::Split(
                Some(Split::Beside),
                start(&["codex", "-m", "x"])
            )))
        );
        assert_eq!(of("/split"), Ok(Some(Command::Split(None, vec![]))));
        assert_eq!(of(" / "), Ok(None));
        for wrong in ["/nope", "/split nope", "/zoom in", "/claude \"x", "x\\"] {
            assert!(of(wrong).is_err(), "{wrong}");
        }
        // Everything in the list works.
        for (name, _, _) in COMMANDS {
            assert!(matches!(of(name), Ok(Some(_))), "{name}");
        }
    }
    #[test]
    fn completion() {
        let texts = |t: &str| -> Vec<String> {
            choices(t, &agents()).into_iter().map(|c| c.text).collect()
        };
        assert_eq!(texts("/c"), ["claude", "codex", "close"]);
        assert_eq!(texts("handoff c"), ["handoff claude", "handoff codex"]);
        assert!(texts("claude x").is_empty());
        let mut line = Line::default();
        let mut run = None;
        let keys = [
            Key::Char('/'),
            Key::Char('c'),
            Key::Down,
            Key::Down,
            Key::Enter,
        ];
        for key in keys {
            if let Next::Run(text) = line.key(key, &agents(), &[]) {
                run = Some(text);
            }
        }
        assert_eq!(run.unwrap(), "codex");
        let mut line = Line::with("clau");
        line.key(Key::Tab, &agents(), &[]);
        assert_eq!((line.text.as_str(), line.at), ("claude ", 7));
    }
    #[test]
    fn editing() {
        let mut line = Line::with("añb");
        let mut press = |keys: &[Key]| {
            for key in keys {
                line.key(*key, &agents(), &["first".into(), "last".into()]);
            }
            line.text.clone()
        };
        assert_eq!(press(&[Key::Left, Key::Backspace]), "ab");
        assert_eq!(press(&[Key::Char('é'), Key::Home, Key::Delete]), "éb");
        assert_eq!(
            press(&[Key::End, Key::Char(' '), Key::Char('x'), Key::Ctrl('w')]),
            "éb "
        );
        assert_eq!(press(&[Key::Up]), "last");
        assert_eq!(press(&[Key::Up, Key::Up]), "first");
        assert_eq!(press(&[Key::Ctrl('u')]), "");
    }
}
