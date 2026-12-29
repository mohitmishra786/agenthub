//! Drives `ah` through a terminal, with stand-ins for the agents in the real sandbox.
#![cfg(target_os = "macos")]
mod common;
use alacritty_terminal::{
    event::VoidListener,
    grid::Dimensions,
    index::{Column, Line},
    term::{Config, Term, TermMode},
    vte::ansi::Processor,
};
use anyhow::Result;
use common::Home;
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use rustix::termios::{LocalModes, Termios, Winsize, tcgetattr, tcsetwinsize};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::process::CommandExt,
    process::{Child, Command},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

struct Size(usize, usize);
impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.1
    }
    fn screen_lines(&self) -> usize {
        self.1
    }
    fn columns(&self) -> usize {
        self.0
    }
}
struct Seen {
    term: Term<VoidListener>,
    parser: Processor,
    raw: Vec<u8>,
}
/// A terminal with a shell that runs `ah` and then waits.
struct Terminal {
    child: Child,
    keys: File,
    /// Keeps the terminal and its mode after `ah` has ended.
    inside: File,
    before: Termios,
    seen: Arc<Mutex<Seen>>,
}
fn winsize(columns: u16, rows: u16) -> Winsize {
    Winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}
impl Terminal {
    fn new(ah: Command) -> Result<Self> {
        let pair = nix::pty::openpty(None, None)?;
        tcsetwinsize(&pair.master, winsize(121, 30))?;
        let inside = File::from(pair.slave);
        let before = tcgetattr(&inside)?;
        let mut shell = Command::new("/bin/sh");
        shell
            .args(["-c", r#""$0" "$@"; echo "ah ended with $?"; exec sleep 60"#])
            .arg(ah.get_program())
            .args(ah.get_args())
            .env_clear()
            .envs(ah.get_envs().filter_map(|(k, v)| Some((k, v?))))
            .current_dir(ah.get_current_dir().unwrap())
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .stdin(inside.try_clone()?)
            .stdout(inside.try_clone()?)
            .stderr(inside.try_clone()?);
        // SAFETY: Both calls are allowed between fork and exec.
        unsafe {
            shell.pre_exec(|| {
                nix::unistd::setsid()?;
                nix::libc::ioctl(0, nix::libc::TIOCSCTTY.into(), 0);
                Ok(())
            });
        }
        let child = shell.spawn()?;
        let keys = File::from(pair.master);
        let mut output = keys.try_clone()?;
        let seen = Arc::new(Mutex::new(Seen {
            term: Term::new(Config::default(), &Size(121, 30), VoidListener),
            parser: Processor::new(),
            raw: vec![],
        }));
        let sink = seen.clone();
        thread::spawn(move || {
            let mut buffer = [0; 64 * 1024];
            while let Ok(n @ 1..) = output.read(&mut buffer) {
                let mut seen = sink.lock().unwrap();
                let Seen { term, parser, raw } = &mut *seen;
                parser.advance(term, &buffer[..n]);
                raw.extend_from_slice(&buffer[..n]);
            }
        });
        Ok(Self {
            child,
            keys,
            inside,
            before,
            seen,
        })
    }
    fn press(&mut self, keys: &str) {
        self.keys.write_all(keys.as_bytes()).unwrap();
    }
    /// The rows of the screen.
    fn rows(&self) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        let grid = seen.term.grid();
        (0..grid.screen_lines())
            .map(|y| {
                let row = &grid[Line(y as i32)];
                let row: String = (0..grid.columns()).map(|x| row[Column(x)].c).collect();
                row.trim_end().to_owned()
            })
            .collect()
    }
    fn text(&self) -> String {
        self.rows().join("\n")
    }
    fn bar(&self) -> String {
        self.rows().last().unwrap().clone()
    }
    fn mode(&self, mode: TermMode) -> bool {
        self.seen.lock().unwrap().term.mode().contains(mode)
    }
    #[track_caller]
    fn wait(&mut self, what: &str, until: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        while !until(self) {
            let ended = self.child.try_wait().unwrap();
            assert!(
                start.elapsed() < Duration::from_secs(20) && ended.is_none(),
                "{what} ({ended:?}):\n{}",
                self.text()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    #[track_caller]
    fn see(&mut self, text: &str) {
        self.wait(text, |t| t.text().contains(text));
    }
    fn command(&mut self, line: &str) {
        self.press("\x1c/");
        self.see("type a command");
        self.press(&format!("{line}\r"));
    }
    fn resize(&mut self, columns: u16, rows: u16) {
        let size = Size(columns.into(), rows.into());
        self.seen.lock().unwrap().term.resize(size);
        tcsetwinsize(&self.keys, winsize(columns, rows)).unwrap();
    }
    fn signal(&self, signal: Signal) {
        let shell = self.child.id().to_string();
        let out = Command::new("pgrep").args(["-P", &shell]).output().unwrap();
        let ah = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        kill(Pid::from_raw(ah), signal).unwrap();
    }
    /// Waits for the end and checks what is left of it.
    #[track_caller]
    fn ended(&mut self, home: &Home) {
        self.ended_with(home, 0);
    }
    #[track_caller]
    fn ended_with(&mut self, home: &Home, code: i32) {
        self.see("ah ended with ");
        let end = format!("ah ended with {code}");
        assert!(self.text().contains(&end), "{}", self.text());
        let after = tcgetattr(&self.inside).unwrap();
        // The kernel sets this one itself whenever a terminal leaves the raw mode.
        let pending = LocalModes::PENDIN;
        assert_eq!(
            after.local_modes - pending,
            self.before.local_modes - pending
        );
        assert_eq!(after.input_modes, self.before.input_modes);
        assert_eq!(after.output_modes, self.before.output_modes);
        assert!(self.mode(TermMode::SHOW_CURSOR));
        for mode in [
            TermMode::ALT_SCREEN,
            TermMode::MOUSE_MODE,
            TermMode::BRACKETED_PASTE,
            TermMode::FOCUS_IN_OUT,
            TermMode::APP_CURSOR,
        ] {
            assert!(!self.seen.lock().unwrap().term.mode().intersects(mode));
        }
        assert_eq!(home.processes(), "", "left behind");
        let leases: i64 = home
            .state()
            .unwrap()
            .db
            .query_row("SELECT count(*) FROM leases", [], |r| r.get(0))
            .unwrap();
        assert_eq!(leases, 0);
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
trait Processes {
    fn processes(&self) -> String;
}
impl Processes for Home {
    /// Programs that were started from this folder.
    fn processes(&self) -> String {
        let out = Command::new("ps")
            .args(["-axo", "command"])
            .output()
            .unwrap();
        let path = self.path.to_string_lossy();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.contains(&*path))
            .collect()
    }
}

/// Answers lines and shows its size.
const AGENT: &str = r#"
# Claude gets settings for its status line.
[ "$1" = --settings ] && shift 2
name=$(basename "$0")
size() { set -- $(stty size); echo "$name is $2x$1"; }
trap size WINCH
trap 'exit 0' QUIT
for last; do :; done
echo "$name on $TERM_PROGRAM starts with $1 [$last]"
size
while true; do
    if read -r line; then echo "$name got $line"; else test $? -gt 128 || exit; fi
done
"#;
fn home() -> Result<Home> {
    let h = Home::new()?;
    for name in ["claude", "codex", "opencode", "gemini"] {
        h.tool(name, AGENT)?;
    }
    Ok(h)
}

#[test]
fn two_agents_side_by_side() -> Result<()> {
    let h = home()?;
    let mut t = Terminal::new(h.ah(&[]))?;
    t.see("Choose an agent below");
    t.see("/opencode");
    t.press("claude --model x\r");
    t.see("claude on agenthub starts with --model [x]");
    t.see("claude is 121x29");
    t.press("one\r");
    t.see("claude got one");
    t.command("codex");
    t.see("codex is 60x29");
    t.see("claude is 60x29");
    t.press("two\r");
    t.see("codex got two");
    let bar = t.bar();
    assert!(
        bar.contains("1 claude sub") && bar.contains("2 codex sub"),
        "{bar}"
    );
    assert!(bar.contains("pressure normal"), "{bar}");
    // Keys go to the pane that was selected.
    t.press("\x1c\x1b[D");
    t.press("three\r");
    t.see("claude got three");
    // A click selects as well.
    t.press("\x1b[<0;100;5M\x1b[<0;100;5m");
    t.press("four\r");
    t.see("codex got four");
    assert!(t.text().lines().nth(3).unwrap().contains('│'));

    t.resize(141, 40);
    t.see("codex is 70x39");
    t.see("claude is 70x39");
    t.press("\x1cz");
    t.see("codex is 141x39");
    assert!(!t.text().contains("claude got"), "{}", t.text());
    t.press("\x1cz");
    t.see("claude got three");
    t.resize(20, 5);
    t.wait("small panes", |t| t.text().contains("9x4"));
    t.resize(141, 40);
    t.see("claude is 70x39");

    // The first Ctrl+\ opens the menu and the second one is a key of the agent.
    t.press("\x1c");
    t.see("hand off");
    t.press("\x1c");
    t.see("codex has ended");
    t.press("\r");
    t.wait("one pane", |t| !t.text().contains('│'));
    t.press("\x1cq");
    t.ended(&h);
    let raw = t.seen.lock().unwrap().raw.clone();
    let count = |text: &[u8]| raw.windows(text.len()).filter(|w| *w == text).count();
    // Every frame is one unit, and nothing but the start clears the screen.
    assert_eq!(count(b"\x1b[?2026h") + 1, count(b"\x1b[?2026l"));
    assert_eq!(count(b"\x1b[2J"), 1);
    Ok(())
}
#[test]
fn handoff_to_new_and_open_agents() -> Result<()> {
    let h = home()?;
    let mut t = Terminal::new(h.ah(&["--auth", "subscription"]))?;
    t.see("Choose an agent below");
    t.press("/claude\r");
    t.see("claude on agenthub starts with  []");
    t.command("handoff codex finish the parser");
    t.see("[Read the handoff");
    let store = h.state()?;
    let goal = |n: usize| -> Result<String> {
        let all = hub_capsule::list(&store)?;
        Ok(all[n]["goal"].as_str().unwrap_or_default().into())
    };
    assert_eq!(goal(0)?, "finish the parser");
    // The one that is open gets the prompt, and the user sends it.
    t.command("handoff claude");
    t.see("Press Enter to send it");
    t.see("capsule_read");
    assert!(!t.text().contains("claude got Read"));
    t.press("\r");
    t.see("claude got Read");
    // The same agent again continues in the same pane.
    t.press("\x1cr");
    t.see("claude on agenthub starts with Read");
    assert_eq!(t.bar().matches("claude").count(), 1, "{}", t.bar());
    t.press("\x1cq");
    t.ended(&h);
    Ok(())
}
#[test]
fn the_action_bar_exports_a_handoff() -> Result<()> {
    let h = home()?;
    let clipboard = h.path.join("clipboard");
    let mut ah = h.ah(&[]);
    h.tool("clip", &format!("exec cat > '{}'", clipboard.display()))?;
    ah.env("AGENTHUB_CLIPBOARD", h.path.join("bin/clip"));
    let mut t = Terminal::new(ah)?;
    t.see("Choose an agent below");
    t.press("\x1b\x1ch");
    t.see("there is no agent to hand off from");
    t.press("\x1c/claude\r");
    t.see("claude on agenthub");
    t.press("\x1ch");
    t.see("[c] copy  [f] save file");
    t.see("[s] summarize  [t] send to pane  [p] preview  [Esc] cancel");
    t.press("p");
    t.see("# Handoff:");
    t.see("Continue the work that claude did here");
    t.press("\x1b");
    t.see("[c] copy");
    t.press("c");
    t.see("claude is on the clipboard");
    assert!(std::fs::read_to_string(&clipboard)?.starts_with("# Handoff:"));
    t.press("\x1chf");
    t.see("saved /");
    t.press("\x1cht");
    t.see("handoff claude");
    t.press("\x1b");
    t.wait("the line is closed", |t| t.bar().contains("idle"));
    t.press("\x1ch");
    t.see("[c] copy");
    t.press("\x1b");
    t.wait("the action bar is closed", |t| t.bar().contains("idle"));
    // The agent has the keys again.
    t.press("four\r");
    t.see("claude got four");
    t.press("\x1cq");
    t.ended(&h);
    Ok(())
}
#[test]
fn a_limit_shows_the_way_to_a_handoff() -> Result<()> {
    let h = home()?;
    // Claude tells its status line how much is used, as the settings on its command line say.
    h.tool("claude", r#"
while [ $# -gt 0 ]; do [ "$1" = --settings ] && settings=$2; shift; done
command=$(printf '%s' "$settings" | sed 's/.*"command":"//; s/","type.*//; s/"}}$//')
reset=$(($(date +%s) + 3600))
line=$(printf '{"session_id":"s1","rate_limits":{"five_hour":{"used_percentage":86,"resets_at":%s}}}' $reset | sh -c "$command")
echo "claude shows <$line>"
while read -r line; do echo "claude got $line"; done"#)?;
    h.tool(
        "codex",
        r#"
echo ready
read -r line
printf '\033[31m\342\226\240 You'"'"'ve hit your 5-hour limit. Try again at 8:40 PM.\033[0m\r\n'
while read -r line; do echo "codex got $line"; done"#,
    )?;
    let mut t = Terminal::new(h.ah(&[]))?;
    t.see("Choose an agent below");
    t.press("claude\r");
    t.see("claude shows <5h 86%>");
    t.wait("the badge", |t| t.bar().contains("5h 86%"));
    t.command("codex");
    t.see("ready");
    t.press("go\r");
    t.see("[codex rate-limited] Press Ctrl+\\ h to export handoff");
    // The handoff exists before anybody asks for it.
    let saved = |h: &Home| {
        let projects = std::fs::read_dir(h.path.join("state/handoffs")).ok()?;
        let files = projects
            .flatten()
            .flat_map(|p| std::fs::read_dir(p.path()).ok())
            .flatten();
        let mut files = files.flatten().map(|e| e.path());
        files.find(|p| !p.ends_with("INDEX.md"))
    };
    t.wait("the file", |_| saved(&h).is_some());
    let text = std::fs::read_to_string(saved(&h).unwrap())?;
    assert!(
        text.contains("Continue the work of an agent that reached its limit"),
        "{text}"
    );
    // The agent and its terminal go on as before.
    t.press("still here\r");
    t.see("codex got still here");
    t.press("\x1ch");
    t.see("[c] copy  [f] save file  [s] summarize  [t] send to pane");
    t.press("\x1b");
    t.wait("the badge of the limit", |t| {
        t.bar().contains("codex") && t.bar().contains("limited")
    });
    t.press("\x1cq");
    t.ended(&h);
    Ok(())
}
#[test]
fn a_step_of_the_limit_updates_the_summary() -> Result<()> {
    let h = home()?;
    h.config("[handoff]\ncheckpoints = true\n")?;
    std::fs::create_dir_all(h.path.join(".claude/projects"))?;
    h.tool("claude", r####"
if [ -n "$AGENTHUB_CHECKPOINT" ]; then
    grep -q 'USER: request 3' || exit 7
    echo '{"type":"result","is_error":false,"result":"## State\\nThe parser works, and the tests of the nested tables are still missing. They come next."}'
    exit
fi
while [ $# -gt 0 ]; do [ "$1" = --settings ] && settings=$2; shift; done
command=$(printf '%s' "$settings" | sed 's/.*"command":"//; s/","type.*//; s/"}}$//')
mkdir -p "$HOME/.claude/projects/work"
now() { date -u +%Y-%m-%dT%H:%M:%S.000Z; }
for n in 1 2 3; do
    printf '{"type":"user","uuid":"u%s","sessionId":"11112222-aaaa-4bbb-8ccc-123456789012","cwd":"%s","timestamp":"%s","message":{"role":"user","content":"request %s of the user"}}\n' $n "$PWD" $(now) $n
    printf '{"type":"assistant","uuid":"a%s","sessionId":"11112222-aaaa-4bbb-8ccc-123456789012","cwd":"%s","timestamp":"%s","message":{"role":"assistant","content":[{"type":"text","text":"answer %s"}]}}\n' $n "$PWD" $(now) $n
done > "$HOME/.claude/projects/work/11112222-aaaa-4bbb-8ccc-123456789012.jsonl"
reset=$(($(date +%s) + 3600))
echo ready
while read -r used; do
    printf '{"session_id":"11112222-aaaa-4bbb-8ccc-123456789012","rate_limits":{"five_hour":{"used_percentage":%s,"resets_at":%s}}}' $used $reset | sh -c "$command"
done"####)?;
    let mut t = Terminal::new(h.ah(&[]))?;
    t.see("Choose an agent below");
    t.press("claude\r");
    t.see("ready");
    t.press("35\r");
    t.wait("the first reading", |t| t.bar().contains("5h 35%"));
    t.press("44\r");
    t.see("claude-haiku-5-5 updated the summary of claude");
    let id = "11112222-aaaa-4bbb-8ccc-123456789012";
    let s = h.state()?.summary(id)?.expect("a summary");
    assert_eq!((s.step, s.body.contains("nested tables")), (Some(40), true));
    // Nothing new happened before the next step, so nothing is spent.
    t.press("61\r");
    t.wait("the next reading", |t| t.bar().contains("5h 61%"));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(h.state()?.summary(id)?.unwrap().ts, s.ts);
    // The summary is no session of the user.
    assert_eq!(h.state()?.latest_sessions(None, None, 9)?.len(), 1);
    t.press("\x1cq");
    t.ended(&h);
    Ok(())
}
#[test]
fn the_limit_offers_a_way_out() -> Result<()> {
    let h = home()?;
    h.config("max_agents = 2\n")?;
    let mut t = Terminal::new(h.ah(&[]))?;
    t.see("Choose an agent below");
    t.press("claude\r");
    t.see("claude on agenthub");
    t.command("hsplit codex");
    t.see("codex is 121x14");
    t.command("gemini");
    t.see("2 agents are running, which is the limit");
    t.press("\x1b");
    t.wait("closed", |t| !t.text().contains("Too many"));
    assert!(t.text().contains("codex on agenthub") && t.text().contains("claude on agenthub"));
    t.command("gemini");
    t.see("Too many agents");
    t.press("1");
    t.see("gemini on agenthub");
    t.wait("claude is gone", |t| {
        !t.text().contains("claude on agenthub")
    });
    assert!(t.text().contains("codex on agenthub"));
    // Handing the work over makes room as well.
    t.command("opencode");
    t.see("Too many agents");
    t.press("h");
    t.see("[--prompt=Read the handoff");
    t.command("quit");
    t.ended(&h);
    Ok(())
}
#[test]
fn signals_give_the_terminal_back() -> Result<()> {
    for signal in [Signal::SIGTERM, Signal::SIGHUP] {
        let h = home()?;
        // An agent that wants to stay, with a child in the background.
        h.tool("claude", "trap '' TERM HUP INT\nsleep 300 &\nprintf '\\033[?1h\\033[?1049h\\033[?1002h'\necho ready\nwhile true; do sleep 1; done")?;
        h.tool("codex", "kill -STOP $$\necho awake again\nexec sleep 300")?;
        let mut t = Terminal::new(h.ah(&[]))?;
        t.see("Choose an agent below");
        t.press("claude\r");
        t.see("ready");
        t.wait("mode of the agent", |t| t.mode(TermMode::APP_CURSOR));
        // The one of Ctrl+\ must not end the workspace.
        t.signal(Signal::SIGQUIT);
        // Nothing else could wake an agent that suspends itself.
        t.command("codex");
        t.see("awake again");
        t.press("\x1c?");
        t.see("Press Ctrl+\\ and then");
        t.signal(signal);
        t.ended(&h);
    }
    Ok(())
}
#[test]
fn a_panic_gives_the_terminal_back() -> Result<()> {
    let h = home()?;
    let mut t = Terminal::new(h.ah(&[]))?;
    t.see("Choose an agent below");
    t.press("claude\r");
    t.see("claude on agenthub");
    t.command("codex");
    t.see("codex on agenthub");
    t.command("panic");
    t.see("a test asked for this");
    t.ended_with(&h, 101);
    Ok(())
}
#[test]
fn a_failure_stays_readable() -> Result<()> {
    let h = home()?;
    h.tool("claude", "echo 'no login found'; exit 3")?;
    let mut t = Terminal::new(h.ah(&[]))?;
    t.see("Choose an agent below");
    t.press("claude\r");
    t.see("claude ended with exit status: 3");
    t.see("no login found");
    t.see("exited");
    h.tool("claude", AGENT)?;
    t.press("r");
    t.see("claude on agenthub starts with  []");
    t.wait("the old one is gone", |t| !t.text().contains("exit status"));
    t.command("nonsense");
    t.see("there is no command /nonsense");
    t.press("\x1b");
    t.command("codex --clone --model y");
    t.see("codex on agenthub starts with");
    t.see("[y]");
    t.command("kill");
    t.wait("closed", |t| !t.text().contains("codex on agenthub"));
    t.command("claude --auth nothing");
    t.see("invalid value 'nothing'");
    t.press("\x1b");
    t.command("close");
    t.see("Choose an agent below");
    t.command("telemetry");
    t.see("Last 7 days");
    t.press("\x1b");
    t.press("\x1c");
    t.press("q");
    t.ended(&h);
    Ok(())
}
#[test]
fn agents_reach_the_hub_through_its_relay() -> Result<()> {
    let h = home()?;
    let ask = |id: u32, method: &str, params: &str| {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#)
    };
    let script = format!(
        "(printf '%s\\n' '{}' '{}' '{}'; sleep 3) | \"$HUB\" mcp | grep -o '\"inputSchema\"' | wc -l | xargs echo tools\n\"$HUB\" hook SessionStart >/dev/null && echo hook works\ncat",
        ask(
            1,
            "initialize",
            r#"{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}"#
        ),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        ask(2, "tools/list", "{}"),
    );
    h.tool("claude", &script)?;
    h.tool("codex", &script)?;
    let mut t = Terminal::new(h.ah(&[]))?;
    t.see("Choose an agent below");
    t.press("claude\r");
    t.see("claude sub");
    t.command("codex");
    t.wait("both", |t| {
        let text = t.text();
        text.matches("tools 11").count() == 2 && text.matches("hook works").count() == 2
    });
    t.press("\x1cq");
    // There is only a question while an agent still seems to work.
    t.wait("end or question", |t| {
        t.text().contains("End all agents") || t.text().contains("ah ended")
    });
    if t.text().contains("End all agents") {
        t.press("y");
    }
    t.ended(&h);
    Ok(())
}
#[test]
fn memory_pressure_is_a_warning() -> Result<()> {
    let h = home()?;
    let level = h.path.join("pressure");
    std::fs::write(&level, "normal")?;
    let mut ah = h.ah(&[]);
    ah.env("AGENTHUB_TEST_PRESSURE", &level);
    let mut t = Terminal::new(ah)?;
    t.see("Choose an agent below");
    t.press("claude\r");
    t.see("pressure normal");
    std::fs::write(&level, "warning")?;
    t.see("is under pressure. Ctrl+\\ r saves a capsule");
    t.press("still here\r");
    t.see("claude got still here");
    t.press("\x1cr");
    t.see("claude on agenthub starts with Read");
    t.see("pressure high");
    std::fs::write(&level, "normal")?;
    t.see("pressure normal");
    t.press("\x1cq");
    t.ended(&h);
    Ok(())
}
#[test]
fn without_a_terminal_the_line_shell_opens() -> Result<()> {
    let h = home()?;
    for args in [&[][..], &["shell"]] {
        let out = h.ah(args).output()?;
        let (_, stderr) = common::text(&out);
        assert!(out.status.success(), "{stderr}");
        assert_eq!(stderr, "claude>");
    }
    Ok(())
}
