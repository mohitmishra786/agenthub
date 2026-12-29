//! `ah` without arguments: several agents side by side in one terminal. Everything here
//! waits for events, so a quiet workspace uses no processor time.
mod command;
mod engine;
mod input;
mod layout;
mod screen;
mod view;

use anyhow::{Context, Result};
use command::{Command, Line};
use engine::{Asked, Engine, Outer};
use hub_acp::{
    Attached,
    checkpoint::{self, Done, Why},
    sense::{self, Reading, Sensed, Watched},
    terminal_size,
};
use hub_capsule::lease::{Ended, Meter};
use hub_schema::{AuthMode, Config, Harness, HarnessKind};
use input::{Input, Key, Mouse, Scanner};
use layout::{Area, Node, Split, neighbour};
use memcage_core::PressureLevel;
use rustix::termios::Winsize;
use screen::Screen;
use std::{
    collections::VecDeque,
    io::Read,
    os::fd::OwnedFd,
    path::PathBuf,
    sync::{Arc, atomic::Ordering::Relaxed},
    time::{Duration, Instant},
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

/// An agent that is ready to start.
pub struct Launch {
    pub cfg: Config,
    pub harness: Harness,
    pub args: Vec<String>,
}
/// Reports that open over the panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Topic {
    Telemetry,
    Auth,
    Skills,
}
/// What the command line does for the workspace.
pub trait Host: Send + Sync + 'static {
    fn config(&self) -> &Config;
    /// Name of the project.
    fn project(&self) -> String;
    /// Names of all agents that can be started, and whether they are installed.
    fn agents(&self) -> Vec<(String, bool)>;
    /// Reads the words of a command like those after `ah`.
    fn launch(&self, words: Vec<String>, capsule: Option<&str>) -> Result<Launch>;
    /// What to tell an agent that is to continue from a capsule.
    fn prompt(&self, capsule: &str) -> String;
    fn report(&self, topic: Topic) -> Result<String>;
    /// Cleans up after earlier programs. Runs after the first frame.
    fn prepare(&self) -> Result<()>;
}

/// Shortest time between two frames.
const FRAME: Duration = Duration::from_millis(8);
/// How long the rest of an escape sequence may take.
const SEQUENCE: Duration = Duration::from_millis(25);
const NOTICE: Duration = Duration::from_secs(6);
/// How long the workspace says that an agent stopped at a limit. Its tab keeps showing it.
const RESCUE: Duration = Duration::from_secs(60);
/// Time between two looks for messages on a screen that changes.
const SCAN: Duration = Duration::from_secs(1);
/// Fewest columns of a pane that is split without being asked to.
const COMFORTABLE: u16 = 50;
/// A program that ends sooner probably printed something to read.
const GLANCE: Duration = Duration::from_secs(10);
/// Variables that describe the terminal around the workspace.
const TERMINALS: &[&str] = &[
    "ALACRITTY_LOG",
    "ALACRITTY_SOCKET",
    "ALACRITTY_WINDOW_ID",
    "GHOSTTY_BIN_DIR",
    "GHOSTTY_RESOURCES_DIR",
    "GHOSTTY_SHELL_FEATURES",
    "ITERM_PROFILE",
    "ITERM_SESSION_ID",
    "KITTY_LISTEN_ON",
    "KITTY_PID",
    "KITTY_WINDOW_ID",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "STY",
    "TERM_SESSION_ID",
    "TMUX",
    "TMUX_PANE",
    "VTE_VERSION",
    "WEZTERM_PANE",
    "WT_SESSION",
    "ZELLIJ",
];

/// Where a new agent appears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Next to the others if there is room, otherwise in place of the current one.
    Auto,
    Split(Split),
    /// In the pane of an agent that ends.
    Instead(u32),
}
/// An agent that starts as soon as another one has ended.
#[derive(Debug, Clone)]
struct Plan {
    words: Vec<String>,
    capsule: Option<String>,
    place: Place,
}
enum Phase {
    Starting,
    Running,
    /// Why, and whether it failed.
    Ended(String, bool),
}
struct Agent {
    id: u32,
    name: String,
    kind: Option<HarnessKind>,
    words: Vec<String>,
    mode: AuthMode,
    phase: Phase,
    started: Instant,
    /// The same moment in the time of the store.
    since: i64,
    workdir: PathBuf,
    size: Winsize,
    engine: Option<Engine>,
    meter: Option<Arc<Meter>>,
    soft_mb: u64,
    /// The user was told that it needs much memory.
    warned: bool,
    /// It rang while nobody looked.
    bell: bool,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
    /// Whether the user or the workspace asked it to end.
    dismissed: bool,
    then: Option<Plan>,
    /// How much it has left.
    reading: Reading,
    /// It stopped at a limit, as its log or its screen says.
    stopped: bool,
    /// When to look at its screen again.
    scan: Option<Instant>,
}
impl Agent {
    fn alive(&self) -> bool {
        !matches!(self.phase, Phase::Ended(..))
    }
    fn working(&self) -> Option<Instant> {
        self.engine
            .as_ref()
            .filter(|_| self.alive())
            .and_then(Engine::working)
    }
    fn footprint(&self) -> u64 {
        self.meter
            .as_ref()
            .filter(|_| self.alive())
            .map_or(0, |m| m.footprint_mb())
    }
    /// Close to the limit where agents get a warning.
    fn heavy(&self) -> bool {
        self.soft_mb > 0 && self.footprint() * 10 >= self.soft_mb * 9
    }
    /// Asks memcage to end the whole process group.
    fn end(&mut self) {
        self.dismissed = true;
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}
enum Question {
    Quit,
    Close(u32),
}
enum Overlay {
    None,
    /// The prefix key was pressed and the next key is a command.
    Menu,
    Line(Line),
    Text {
        title: String,
        lines: Vec<String>,
        top: usize,
        left: usize,
        /// The agent whose handoff this shows.
        back: Option<u32>,
    },
    Ask(Question),
    /// Too many agents run to start this one.
    Limit(Plan),
    /// Ways to pass on the work of an agent.
    Export(u32),
}
/// Ways to pass on work that need no other pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Out {
    Copy,
    File,
    Preview,
}
/// What happens with a capsule once it is saved.
enum Then {
    /// Another agent, new or open, goes on.
    Give(Vec<String>),
    /// A new one of the same kind goes on in the same pane.
    Rotate,
    /// The agent makes room for another one.
    Replace(Plan),
}
enum Event {
    Started(u32, Box<Started>),
    Ended(u32, Result<Option<Ended>>),
    Report(String, Result<String>),
    Capsule(u32, Result<String>, Then),
    /// A packet of an agent: its text and what became of it.
    Exported(u32, Out, Result<(String, String)>),
    Sensed(u32, Sensed),
    Summarized(u32, Result<Done>),
    Notice(String),
}
struct Started {
    screen: OwnedFd,
    meter: Arc<Meter>,
    soft_mb: u64,
    workdir: PathBuf,
}

struct App {
    host: Arc<dyn Host>,
    outer: Arc<Outer>,
    screen: Screen,
    scanner: Scanner,
    events: mpsc::UnboundedSender<Event>,
    size: Winsize,
    agents: Vec<Agent>,
    /// The panes on the screen. Other agents run without one.
    layout: Option<Node>,
    zoomed: bool,
    focus: u32,
    next: u32,
    overlay: Overlay,
    history: Vec<String>,
    notices: VecDeque<String>,
    /// The notice in the status bar, and until when.
    notice: Option<(String, Instant)>,
    /// The pane where a mouse button went down.
    held: Option<u32>,
    redraw: bool,
    drawn: Option<Instant>,
    sequence: Option<Instant>,
    leaving: bool,
}

/// Runs the workspace until the user leaves it.
pub async fn run(host: Arc<dyn Host>) -> Result<()> {
    let settings = host.config().workspace.clone();
    let mut resized = signal(SignalKind::window_change())?;
    let mut continued = signal(SignalKind::from_raw(nix::libc::SIGCONT))?;
    let mut ends = [
        signal(SignalKind::terminate())?,
        signal(SignalKind::hangup())?,
        signal(SignalKind::interrupt())?,
    ];
    // Handled, and not ignored, because agents would inherit that.
    let mut quits = signal(SignalKind::quit())?;
    let (events, mut inbox) = mpsc::unbounded_channel();
    let outer = Arc::new(Outer::new(truecolor()));
    let size = terminal_size();
    let screen = Screen::open((size.ws_col, size.ws_row), settings.mouse)?;
    let mut app = App {
        outer: outer.clone(),
        screen,
        scanner: Scanner::new(settings.prefix_byte()?),
        events: events.clone(),
        size,
        agents: vec![],
        layout: None,
        zoomed: false,
        focus: 0,
        next: 1,
        overlay: Overlay::Line(Line::default()),
        history: vec![],
        notices: VecDeque::new(),
        notice: None,
        held: None,
        redraw: true,
        drawn: None,
        sequence: None,
        leaving: false,
        host,
    };
    app.draw()?;
    {
        let events = events.clone();
        hub_schema::redirect_notices(move |text| {
            let _ = events.send(Event::Notice(text.into()));
        });
        let host = app.host.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = host.prepare() {
                hub_schema::notice(&format!("cleanup of earlier agents failed: {e:#}"));
            }
        });
    }
    let mut keys = keyboard()?;
    loop {
        if app.leaving && app.agents.iter().all(|a| a.task.is_none()) {
            return Ok(());
        }
        let due = app.due();
        let [term, hangup, interrupt] = &mut ends;
        tokio::select! {
            biased;
            bytes = keys.recv(), if !app.leaving => match bytes {
                Some(bytes) => app.input(&bytes),
                // The terminal is gone.
                None => app.leave(),
            },
            Some(event) = inbox.recv() => app.event(event),
            _ = resized.recv() => app.resize(),
            _ = term.recv() => app.leave(),
            _ = hangup.recv() => app.leave(),
            _ = interrupt.recv() => app.leave(),
            _ = quits.recv() => {}
            _ = continued.recv() => {
                app.screen.enter()?;
                app.redraw = true;
            }
            _ = outer.wake.notified() => app.wake(),
            () = async { tokio::time::sleep_until(due.unwrap().into()).await }, if due.is_some() => {
                app.tick();
            }
        }
        if app.redraw && app.drawn.is_none_or(|t| t.elapsed() >= FRAME) {
            app.draw()?;
        }
    }
}
/// Reads the terminal on a thread, because such a read cannot be cancelled.
fn keyboard() -> Result<mpsc::UnboundedReceiver<Vec<u8>>> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("keyboard".into())
        .spawn(move || {
            let mut buffer = [0; 4096];
            let mut input = std::io::stdin();
            loop {
                match input.read(&mut buffer) {
                    Ok(n @ 1..) => {
                        if tx.send(buffer[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    _ => break,
                }
            }
        })?;
    Ok(rx)
}
fn truecolor() -> bool {
    std::env::var("COLORTERM").is_ok_and(|v| matches!(v.as_str(), "truecolor" | "24bit"))
}

impl App {
    fn agent(&self, id: u32) -> Option<&Agent> {
        self.agents.iter().find(|a| a.id == id)
    }
    fn agent_mut(&mut self, id: u32) -> Option<&mut Agent> {
        self.agents.iter_mut().find(|a| a.id == id)
    }
    fn alive(&self) -> usize {
        self.agents.iter().filter(|a| a.alive()).count()
    }
    fn panes(&self) -> Vec<(u32, Area)> {
        let area = Area {
            x: 0,
            y: 0,
            width: self.size.ws_col,
            // The last line belongs to the workspace.
            height: self.size.ws_row.saturating_sub(1),
        };
        match &self.layout {
            None => vec![],
            Some(_) if self.zoomed => vec![(self.focus, area)],
            Some(layout) => layout.arrange(area),
        }
    }
    fn say(&mut self, text: impl Into<String>) {
        self.say_for(text, NOTICE);
    }
    fn say_for(&mut self, text: impl Into<String>, time: Duration) {
        let text = text.into();
        self.notices.push_front(text.clone());
        self.notices.truncate(100);
        self.notice = Some((text, Instant::now() + time));
        self.redraw = true;
    }

    /// The next moment when something has to happen without an event.
    fn due(&self) -> Option<Instant> {
        let frame = self
            .redraw
            .then(|| self.drawn.map_or_else(Instant::now, |t| t + FRAME));
        let notice = self.notice.as_ref().map(|(_, until)| *until);
        let rests = self.agents.iter().filter_map(Agent::working);
        let scans = self.agents.iter().filter_map(|a| a.scan);
        [frame, notice, self.sequence]
            .into_iter()
            .flatten()
            .chain(rests)
            .chain(scans)
            .min()
    }
    fn tick(&mut self) {
        let now = Instant::now();
        if self.sequence.is_some_and(|t| t <= now) {
            self.sequence = None;
            if let Some(input) = self.scanner.flush() {
                self.on(input);
            }
        }
        if self.notice.as_ref().is_some_and(|(_, until)| *until <= now) {
            self.notice = None;
        }
        for n in 0..self.agents.len() {
            let a = &mut self.agents[n];
            if a.scan.take_if(|t| *t <= now).is_none() || a.stopped || !a.alive() {
                continue;
            }
            let text = a.engine.as_ref().map(Engine::text).unwrap_or_default();
            if hub_adapters::signals::limit_on_screen(&text) {
                let id = a.id;
                self.rescue(id);
                self.shadow(id);
            }
        }
        // Otherwise an agent has just stopped working.
        self.redraw = true;
    }
    /// Says that an agent stopped at a limit and how its work goes on.
    fn rescue(&mut self, id: u32) {
        let key = self.prefix();
        let Some(a) = self.agent_mut(id).filter(|a| !a.stopped) else {
            return;
        };
        a.stopped = true;
        let text = format!("[{} rate-limited] Press {key} h to export handoff", a.name);
        self.say_for(text, RESCUE);
    }
    /// Saves the handoff of an agent whose screen says that it stopped.
    fn shadow(&self, id: u32) {
        let Some(a) = self.agent(id) else { return };
        let work = self.work(id);
        let (name, events) = (a.name.clone(), self.events.clone());
        tokio::task::spawn_blocking(move || {
            let saved = work.map(|w| w.shadow()).transpose();
            if let Err(e) = saved {
                let text = format!("the handoff of {name} was not saved: {e:#}");
                let _ = events.send(Event::Notice(text));
            }
        });
    }
    fn sensed(&mut self, id: u32, sensed: Sensed) {
        match sensed {
            Sensed::Reading(reading) => {
                if let Some(a) = self.agent_mut(id) {
                    // A new window of the limit has begun.
                    a.stopped &= reading.limited || !a.reading.limited;
                    a.reading = reading;
                }
            }
            Sensed::Stopped(_) => self.rescue(id),
            Sensed::Summary(model) => {
                let name = self.agent(id).map_or("", |a| a.name.as_str());
                let text = format!("{model} updated the summary of {name} for handoffs");
                self.say(text);
            }
        }
    }
    /// Has the small model of the same harness summarize the session of an agent now.
    fn summarize(&mut self, id: u32) {
        let Some(a) = self.agent(id) else { return };
        let Some(session) = a.reading.session.clone() else {
            return self.say(format!(
                "the log of {} is not read yet. Try again in some seconds",
                a.name
            ));
        };
        let text = format!("a small model summarizes the session of {}", a.name);
        let mut cfg = self.host.config().clone();
        if a.name == hub_schema::auth::ANTIGRAVITY {
            cfg.harness.clone_from(&a.name);
        }
        let events = self.events.clone();
        self.say_for(text, Duration::from_secs(cfg.handoff.timeout_secs));
        tokio::spawn(async move {
            let done = checkpoint::run(&cfg, &session, Why::Asked).await;
            let _ = events.send(Event::Summarized(id, done));
        });
    }
    fn summarized(&mut self, id: u32, done: Result<Done>) {
        let text = match done {
            Ok(Done::Saved(s)) => format!(
                "{} wrote a summary in {:.1} s. Handoffs contain it now",
                s.model,
                s.ms as f64 / 1000.0
            ),
            Ok(Done::Unchanged) => "nothing happened since the last summary".into(),
            Ok(Done::Busy) => "another summary is being written".into(),
            Ok(Done::Limited) => {
                "the account has reached its limit, so no model was asked. Handoffs work without a summary".into()
            }
            Err(e) => format!("there is no summary: {e:#}. Handoffs work without one"),
        };
        self.say(text);
        if matches!(self.overlay, Overlay::None) && self.work(id).is_some() {
            self.overlay = Overlay::Export(id);
        }
    }
    /// A pane or a measurement changed.
    fn wake(&mut self) {
        self.redraw = true;
        for asked in self.outer.asked() {
            match asked {
                Asked::Copy(text) => self.screen.copy(&text),
                Asked::Bell(id) => {
                    self.screen.pass("\x07");
                    let focus = self.focus;
                    if let Some(a) = self.agent_mut(id).filter(|_| id != focus) {
                        a.bell = true;
                    }
                }
                Asked::Reset(id) => {
                    if let Some(a) = self.agent(id) {
                        let text = format!(
                            "{} sent output that its screen could not handle. The screen was reset",
                            a.name
                        );
                        if let Some(engine) = &a.engine {
                            engine.refresh();
                        }
                        self.say(text);
                    }
                }
            }
        }
        for n in 0..self.agents.len() {
            let a = &mut self.agents[n];
            let strained = a
                .meter
                .as_ref()
                .is_some_and(|m| m.pressure() != PressureLevel::Normal);
            let heavy = a.heavy();
            if !a.alive() || a.warned || !(heavy || strained) {
                // Another warning needs a clear recovery before.
                a.warned &= heavy || strained;
                continue;
            }
            a.warned = true;
            let reason = if heavy {
                format!("{} uses {} of {} MB", a.name, a.footprint(), a.soft_mb)
            } else {
                "the memory of this Mac is under pressure".into()
            };
            let key = self.prefix();
            self.say(format!(
                "{reason}. {key} r saves a capsule and continues in a new agent"
            ));
        }
    }
    fn prefix(&self) -> String {
        let name = &self.host.config().workspace.prefix;
        format!("Ctrl+{}", name[5..].to_uppercase())
    }

    fn resize(&mut self) {
        let size = terminal_size();
        if size != self.size {
            self.size = size;
            self.screen.resize((size.ws_col, size.ws_row));
            self.arrange();
        }
        self.redraw = true;
    }
    /// The size of a pane, also in the pixels that some agents ask for.
    fn winsize(&self, area: Area) -> Winsize {
        let pixels = |all: u16, cells: u16, part: u16| {
            (u32::from(all) * u32::from(part) / u32::from(cells.max(1))) as u16
        };
        Winsize {
            ws_row: area.height.max(1),
            ws_col: area.width.max(2),
            ws_xpixel: pixels(self.size.ws_xpixel, self.size.ws_col, area.width),
            ws_ypixel: pixels(self.size.ws_ypixel, self.size.ws_row, area.height),
        }
    }
    /// Gives every agent the size of its pane.
    fn arrange(&mut self) {
        if self.layout.is_none() || self.alive() == 0 {
            self.zoomed = false;
        }
        let panes = self.panes();
        for n in 0..self.agents.len() {
            let area = panes.iter().find(|(id, _)| *id == self.agents[n].id);
            let size = area.map(|(_, area)| self.winsize(*area));
            let a = &mut self.agents[n];
            a.size = size.unwrap_or(a.size);
            if let Some(engine) = &a.engine {
                engine.show(size.is_some());
                engine.resize(a.size);
            }
        }
        self.redraw = true;
    }
    fn select(&mut self, id: u32) {
        if self.agent(id).is_none() {
            return;
        }
        if id != self.focus {
            for (id, focused) in [(self.focus, false), (id, true)] {
                if let Some(engine) = self.agent(id).and_then(|a| a.engine.as_ref()) {
                    engine.focus(focused);
                }
            }
        }
        let shown = self
            .layout
            .as_ref()
            .is_some_and(|l| l.panes().contains(&id));
        if !shown {
            match &mut self.layout {
                Some(layout) => layout.replace(self.focus, id),
                None => self.layout = Some(Node::Pane(id)),
            }
        }
        self.focus = id;
        if let Some(a) = self.agent_mut(id) {
            a.bell = false;
        }
        self.arrange();
    }
    /// Whether the agent has a pane of a usable size after this.
    fn place(&mut self, id: u32, place: Place) {
        let Some(layout) = &self.layout else {
            self.layout = Some(Node::Pane(id));
            return self.select(id);
        };
        let split = |how, width, height| {
            let mut new = layout.clone();
            new.split(self.focus, id, how);
            let area = Area {
                x: 0,
                y: 0,
                width: self.size.ws_col,
                height: self.size.ws_row.saturating_sub(1),
            };
            new.arrange(area)
                .iter()
                .all(|(_, a)| a.width >= width && a.height >= height)
                .then_some(new)
        };
        let new = match place {
            Place::Instead(old) => {
                let mut new = layout.clone();
                new.replace(old, id);
                Some(new)
            }
            Place::Auto if self.host.config().workspace.auto_split => {
                split(Split::Beside, COMFORTABLE, 5)
            }
            Place::Auto => None,
            Place::Split(how) => {
                let new = split(how, 10, 3);
                if new.is_none() {
                    self.say("there is no room for another pane. The agent takes this one");
                }
                new
            }
        };
        if new.is_some() {
            self.layout = new;
        }
        self.zoomed = false;
        self.select(id);
    }

    fn launch(&mut self, plan: Plan) {
        if self.leaving {
            return;
        }
        if self.alive() >= self.host.config().max_agents as usize {
            self.overlay = Overlay::Limit(plan);
            self.redraw = true;
            return;
        }
        let words = plan.words;
        let launch = self
            .host
            .launch(words.clone(), plan.capsule.as_deref())
            .and_then(|l| {
                let mode = l.cfg.account(&l.harness, &l.cfg.choice)?.mode;
                Ok((l, mode))
            });
        let (launch, mode) = match launch {
            Ok(launch) => launch,
            Err(e) => return self.say(format!("{e:#}")),
        };
        let id = self.next;
        self.next += 1;
        self.agents.push(Agent {
            id,
            name: launch.harness.name.clone(),
            kind: launch.harness.kind,
            words,
            mode,
            phase: Phase::Starting,
            started: Instant::now(),
            since: hub_schema::now(),
            workdir: PathBuf::new(),
            size: self.size,
            engine: None,
            meter: None,
            soft_mb: 0,
            warned: false,
            bell: false,
            stop: None,
            task: None,
            dismissed: false,
            then: None,
            reading: Reading::default(),
            stopped: false,
            scan: None,
        });
        self.place(id, plan.place);
        let (stop, stopped) = oneshot::channel();
        let events = self.events.clone();
        let agent = self.agent_mut(id).expect("it was just added");
        let size = agent.size;
        agent.stop = Some(stop);
        agent.task = Some(tokio::spawn(async move {
            let ended = supervise(id, launch, size, stopped, &events).await;
            let _ = events.send(Event::Ended(id, ended));
        }));
    }
    fn event(&mut self, event: Event) {
        self.redraw = true;
        match event {
            Event::Started(id, started) => {
                let lines = self.host.config().workspace.scrollback as usize;
                let outer = self.outer.clone();
                let Some(a) = self.agent_mut(id) else { return };
                let wake = outer.clone();
                started.meter.on_change(move || wake.wake.notify_one());
                a.meter = Some(started.meter);
                a.soft_mb = started.soft_mb;
                a.workdir = started.workdir;
                a.phase = Phase::Running;
                a.started = Instant::now();
                match Engine::new(id, started.screen, a.size, lines, outer) {
                    // The size may have changed since the start.
                    Ok(engine) => {
                        engine.refresh();
                        a.engine = Some(engine);
                        self.arrange();
                    }
                    Err(e) => {
                        a.end();
                        self.say(format!("the pane could not be opened: {e:#}"));
                    }
                }
            }
            Event::Ended(id, ended) => self.ended(id, ended),
            Event::Report(title, text) => {
                let text = text.unwrap_or_else(|e| format!("{e:#}"));
                self.open(title, &text);
            }
            Event::Capsule(id, capsule, then) => match capsule {
                Ok(capsule) => self.handed(id, capsule, then),
                Err(e) => self.say(format!("the capsule could not be saved: {e:#}")),
            },
            Event::Exported(id, out, done) => self.exported(id, out, done),
            Event::Sensed(id, sensed) => self.sensed(id, sensed),
            Event::Summarized(id, done) => self.summarized(id, done),
            Event::Notice(text) => self.say(text),
        }
    }
    fn ended(&mut self, id: u32, ended: Result<Option<Ended>>) {
        let Some(a) = self.agent_mut(id) else { return };
        a.task = None;
        a.stop = None;
        let brief = a.started.elapsed() < GLANCE;
        let (text, failed) = match &ended {
            Ok(None) => (String::new(), false),
            Ok(Some(e)) if e.success().is_ok() => (format!("{} has ended", a.name), false),
            Ok(Some(e)) => (e.to_string(), true),
            Err(e) => (format!("{e:#}"), true),
        };
        let keep = !a.dismissed && (failed || brief);
        a.phase = Phase::Ended(text, failed);
        let then = a.then.take();
        if let Some(plan) = then {
            self.launch(plan);
            // The new one may not have started and has no pane then.
        }
        if !keep {
            self.remove(id);
        }
    }
    /// Forgets an agent that has ended.
    fn remove(&mut self, id: u32) {
        self.agents.retain(|a| a.id != id);
        if self.held == Some(id) {
            self.held = None;
        }
        let shown = self
            .layout
            .as_ref()
            .is_some_and(|l| l.panes().contains(&id));
        if shown {
            let hidden = self.hidden();
            self.layout = match self.layout.take() {
                // An agent without a pane takes over the only one.
                Some(Node::Pane(_)) => hidden.map(Node::Pane),
                Some(mut layout) => {
                    layout.remove(id);
                    Some(layout)
                }
                None => None,
            };
            self.zoomed &= self.focus != id;
        }
        if self.focus == id || self.agent(self.focus).is_none() {
            match self.layout.as_ref().and_then(|l| l.panes().last().copied()) {
                Some(next) => self.select(next),
                None => self.focus = 0,
            }
        }
        if self.agents.is_empty() && !self.leaving && matches!(self.overlay, Overlay::None) {
            self.overlay = Overlay::Line(Line::default());
        }
        self.arrange();
    }
    /// The latest agent without a pane.
    fn hidden(&self) -> Option<u32> {
        let shown = self.layout.as_ref().map(Node::panes).unwrap_or_default();
        let ids = self.agents.iter().rev().map(|a| a.id);
        ids.into_iter().find(|id| !shown.contains(id))
    }
    fn leave(&mut self) {
        self.leaving = true;
        self.overlay = Overlay::None;
        for a in &mut self.agents {
            a.then = None;
            a.end();
        }
        self.redraw = true;
    }

    /// Where the work of an agent is, for the compiler of handoffs.
    fn work(&self, id: u32) -> Option<Work> {
        let a = self.agent(id).filter(|a| a.engine.is_some())?;
        Some(Work {
            cfg: self.host.config().clone(),
            kind: a.kind,
            name: a.name.clone(),
            workdir: a.workdir.clone(),
            since: a.since,
        })
    }
    /// Saves the state of the focused agent for another one.
    fn hand_off(&mut self, then: Then) {
        let id = self.focus;
        let Some(work) = self.work(id) else {
            return self.say("there is no agent to hand off from");
        };
        let goal = match &then {
            Then::Give(words) if words.len() > 1 => Some(words[1..].join(" ")),
            _ => None,
        };
        let events = self.events.clone();
        self.say("saving a capsule");
        tokio::task::spawn_blocking(move || {
            let save = || {
                let (db, packet) = work.packet(goal.as_deref())?;
                hub_handoff::save_capsule(&db, &packet, false)
            };
            let _ = events.send(Event::Capsule(id, save(), then));
        });
    }
    /// Passes the work of an agent on without another pane.
    fn export(&mut self, id: u32, out: Out) {
        let Some(work) = self.work(id) else {
            return self.say("there is no agent to hand off from");
        };
        let events = self.events.clone();
        tokio::task::spawn_blocking(move || {
            let _ = events.send(Event::Exported(id, out, work.export(out)));
        });
    }
    fn exported(&mut self, id: u32, out: Out, done: Result<(String, String)>) {
        match done {
            Err(e) => self.say(format!("the handoff failed: {e:#}")),
            Ok((text, title)) if out == Out::Preview => {
                self.open(title, &text);
                if let Overlay::Text { back, .. } = &mut self.overlay {
                    *back = Some(id);
                }
            }
            Ok((text, said)) => {
                if out == Out::Copy && !text.is_empty() {
                    self.screen.copy(&text);
                }
                self.say(said);
            }
        }
    }
    fn handed(&mut self, from: u32, capsule: String, then: Then) {
        self.notice = None;
        let short = &capsule[..12.min(capsule.len())];
        match then {
            Then::Give(words) => {
                let name = words[0].clone();
                let open = self
                    .agents
                    .iter()
                    .find(|a| a.name == name && a.id != from && a.engine.is_some() && a.alive());
                if let Some(id) = open.map(|a| a.id) {
                    let prompt = self.host.prompt(&capsule);
                    self.select(id);
                    if let Some(engine) = self.agent(id).and_then(|a| a.engine.as_ref()) {
                        engine.paste(prompt.as_bytes());
                    }
                    self.say(format!(
                        "{name} has the prompt for capsule {short}. Press Enter to send it"
                    ));
                    return;
                }
                self.launch(Plan {
                    words: vec![name],
                    capsule: Some(capsule),
                    place: Place::Auto,
                });
            }
            Then::Rotate => {
                let Some(a) = self.agent_mut(from) else {
                    return;
                };
                a.then = Some(Plan {
                    // Options of `ah` and the agent stay, a first prompt would be repeated.
                    words: options(&a.words),
                    capsule: Some(capsule),
                    place: Place::Instead(from),
                });
                self.finish(from);
            }
            Then::Replace(plan) => {
                if let Some(a) = self.agent_mut(from) {
                    a.then = Some(Plan {
                        capsule: Some(capsule),
                        place: Place::Instead(from),
                        ..plan
                    });
                }
                self.finish(from);
            }
        }
    }
    /// Ends an agent, or carries on at once if it already has.
    fn finish(&mut self, id: u32) {
        let Some(a) = self.agent_mut(id) else { return };
        a.end();
        if !a.alive() {
            let then = a.then.take();
            if let Some(plan) = then {
                self.launch(plan);
            }
            self.remove(id);
        }
    }

    fn open(&mut self, title: String, text: &str) {
        self.overlay = Overlay::Text {
            title,
            lines: text.lines().map(str::to_owned).collect(),
            top: 0,
            left: 0,
            back: None,
        };
        self.redraw = true;
    }
    fn report(&mut self, title: &str, topic: Topic) {
        let (host, events, title) = (self.host.clone(), self.events.clone(), title.to_owned());
        self.open(title.clone(), "Reading the store");
        tokio::task::spawn_blocking(move || {
            let _ = events.send(Event::Report(title, host.report(topic)));
        });
    }
    fn perform(&mut self, command: Command) {
        self.redraw = true;
        match command {
            Command::Start(words) => self.launch(Plan {
                words,
                capsule: None,
                place: Place::Auto,
            }),
            Command::Split(how, words) => {
                let how = how.unwrap_or_else(|| self.roomy());
                if !words.is_empty() {
                    return self.launch(Plan {
                        words,
                        capsule: None,
                        place: Place::Split(how),
                    });
                }
                match self.hidden() {
                    Some(id) if self.layout.is_some() => self.place(id, Place::Split(how)),
                    _ => {
                        let name = if how == Split::Beside {
                            "vsplit"
                        } else {
                            "hsplit"
                        };
                        self.overlay = Overlay::Line(Line::with(&format!("{name} ")));
                    }
                }
            }
            Command::Zoom => {
                self.zoomed = !self.zoomed && self.layout.is_some();
                self.arrange();
            }
            Command::Handoff(words) => match words.first() {
                None => self.overlay = Overlay::Line(Line::with("handoff ")),
                Some(name)
                    if self.agent(self.focus).is_some_and(|a| a.name == *name)
                        && words.len() == 1 =>
                {
                    self.hand_off(Then::Rotate)
                }
                Some(name) if !self.host.agents().iter().any(|(n, _)| n == name) => {
                    self.say(format!("there is no agent {name}"))
                }
                Some(_) => self.hand_off(Then::Give(words)),
            },
            Command::Rotate => self.hand_off(Then::Rotate),
            Command::Hide => {
                let id = self.focus;
                if let Some(layout) = self.layout.as_mut().filter(|l| l.panes().len() > 1) {
                    layout.remove(id);
                    let next = layout.panes()[0];
                    self.zoomed = false;
                    self.select(next);
                } else {
                    match self.hidden() {
                        Some(next) => self.select(next),
                        None => self.say("this is the only agent"),
                    }
                }
            }
            Command::Close => {
                let Some(a) = self.agent(self.focus) else {
                    return;
                };
                if a.working().is_some() {
                    self.overlay = Overlay::Ask(Question::Close(a.id));
                } else {
                    self.finish(a.id);
                }
            }
            Command::Kill => self.finish(self.focus),
            Command::Telemetry => self.report("Telemetry of the last 7 days", Topic::Telemetry),
            Command::Auth => self.report("Accounts", Topic::Auth),
            Command::Skills => self.report("Skills", Topic::Skills),
            Command::Notices => {
                let all: Vec<_> = self.notices.iter().cloned().collect();
                let text = if all.is_empty() {
                    "There are no notices.".into()
                } else {
                    all.join("\n")
                };
                self.open("Notices, the latest first".into(), &text);
            }
            Command::Help => {
                let text = command::help(&self.prefix(), &self.host.agents());
                self.open("Help".into(), &text);
            }
            Command::Quit => {
                if self.agents.iter().any(|a| a.working().is_some()) {
                    self.overlay = Overlay::Ask(Question::Quit);
                } else {
                    self.leave();
                }
            }
        }
    }
    /// The direction in which the current pane has more room.
    fn roomy(&self) -> Split {
        let area = self
            .panes()
            .iter()
            .find(|(id, _)| *id == self.focus)
            .map(|(_, a)| *a);
        // Cells are about twice as high as wide.
        match area {
            Some(a) if a.width < 2 * COMFORTABLE && a.height * 2 > a.width => Split::Below,
            _ => Split::Beside,
        }
    }

    fn input(&mut self, bytes: &[u8]) {
        for input in self.scanner.feed(bytes) {
            self.on(input);
        }
        self.sequence = self.scanner.waiting().then(|| Instant::now() + SEQUENCE);
    }
    fn on(&mut self, input: Input) {
        match input {
            Input::Keys(mut bytes) => {
                // The rest of fast typing goes to the agent once the menu is closed.
                while !bytes.is_empty() {
                    if matches!(self.overlay, Overlay::None) {
                        return self.typed(bytes);
                    }
                    let (key, n) = input::key(&bytes);
                    bytes.drain(..n);
                    if let Some(key) = key {
                        self.key(key);
                    }
                    self.redraw = true;
                }
            }
            Input::Prefix => {
                self.redraw = true;
                self.notice = None;
                match self.overlay {
                    Overlay::None => self.overlay = Overlay::Menu,
                    Overlay::Menu => {
                        self.overlay = Overlay::None;
                        let byte = self.host.config().workspace.prefix_byte().unwrap_or(0x1c);
                        if let Some(engine) = self.engine() {
                            engine.send_control(byte);
                        }
                    }
                    _ => self.overlay = Overlay::Menu,
                }
            }
            Input::Paste(text) => {
                if let Overlay::Line(line) = &mut self.overlay {
                    line.insert(&String::from_utf8_lossy(&text));
                    self.redraw = true;
                } else if matches!(self.overlay, Overlay::None)
                    && let Some(engine) = self.engine()
                {
                    engine.paste(&text);
                }
            }
            Input::Mouse(m) => self.pointer(m),
            Input::Focus(focused) => {
                if let Some(engine) = self.engine() {
                    engine.focus(focused);
                }
            }
            Input::Color(which, rgb) => self.outer.set_color(which, rgb),
            Input::Kitty => {
                self.outer.kitty.store(true, Relaxed);
                self.screen.kitty();
                self.redraw = true;
            }
        }
    }
    /// The engine of the agent that gets the input.
    fn engine(&self) -> Option<&Engine> {
        self.agent(self.focus)
            .filter(|a| a.alive())
            .and_then(|a| a.engine.as_ref())
    }
    fn typed(&mut self, bytes: Vec<u8>) {
        if let Some(engine) = self.engine() {
            return engine.send(bytes);
        }
        let ended = self.agent(self.focus).is_some_and(|a| !a.alive());
        let (key, n) = input::key(&bytes);
        if let Some(key) = key {
            match key {
                Key::Enter | Key::Esc if ended => self.remove(self.focus),
                Key::Char('r') if ended => {
                    let id = self.focus;
                    let words = self.agent(id).map(|a| a.words.clone()).unwrap_or_default();
                    self.launch(Plan {
                        words,
                        capsule: None,
                        place: Place::Instead(id),
                    });
                    if self.focus != id {
                        self.remove(id);
                    }
                }
                _ if ended || !self.agents.is_empty() => {}
                Key::Ctrl('c' | 'd') => self.leave(),
                Key::Char(c) => {
                    let mut line = Line::default();
                    line.insert(&c.to_string());
                    self.overlay = Overlay::Line(line);
                    self.redraw = true;
                    self.on(Input::Keys(bytes[n..].to_vec()));
                }
                _ => {}
            }
        }
    }
    fn pointer(&mut self, m: Mouse) {
        let panes = self.panes();
        if let Overlay::Text { top, .. } = &mut self.overlay {
            if let Some(up) = m.wheel() {
                *top = top.saturating_add_signed(-3 * up as isize);
                self.redraw = true;
            }
            return;
        }
        if !matches!(self.overlay, Overlay::None) {
            return;
        }
        let press = m.click();
        if press && m.y + 1 == self.size.ws_row {
            if let Some(id) = view::tab_at(self, m.x) {
                self.select(id);
            }
            return;
        }
        let under = panes.iter().find(|(_, a)| a.contains(m.x, m.y));
        // A selection that leaves its pane still belongs to it.
        let target = match self.held {
            Some(id) if m.wheel().is_none() => panes.iter().find(|(p, _)| *p == id),
            _ => under,
        };
        let Some(&(id, area)) = target else { return };
        if press {
            if id != self.focus {
                // The first click only selects.
                return self.select(id);
            }
            self.held = Some(id);
        }
        if m.release {
            self.held = None;
        }
        if let Some(engine) = self
            .agent(id)
            .filter(|a| a.alive())
            .and_then(|a| a.engine.as_ref())
        {
            engine.mouse(Mouse {
                x: m.x.clamp(area.x, area.x + area.width.max(1) - 1) - area.x,
                y: m.y.clamp(area.y, area.y + area.height.max(1) - 1) - area.y,
                ..m
            });
            self.redraw = true;
        }
    }
    /// A key for the workspace.
    fn key(&mut self, key: Key) {
        match std::mem::replace(&mut self.overlay, Overlay::None) {
            Overlay::None => {}
            Overlay::Menu => self.menu(key),
            Overlay::Line(mut line) => {
                let agents = self.host.agents();
                match line.key(key, &agents, &self.history) {
                    command::Next::Edit => self.overlay = Overlay::Line(line),
                    command::Next::Cancel if self.agents.is_empty() => {
                        if matches!(key, Key::Ctrl(_)) {
                            self.leave();
                        }
                    }
                    command::Next::Cancel => {}
                    command::Next::Run(text) => match command::parse(&text, &agents) {
                        Ok(Some(command)) => {
                            self.history.retain(|h| *h != text);
                            self.history.push(text);
                            self.perform(command);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            self.say(e.to_string());
                            self.overlay = Overlay::Line(line);
                        }
                    },
                }
            }
            Overlay::Text {
                title,
                lines,
                mut top,
                mut left,
                back,
            } => {
                let page = usize::from(self.size.ws_row).saturating_sub(8).max(1);
                match key {
                    Key::Up | Key::Char('k') => top = top.saturating_sub(1),
                    Key::Down | Key::Char('j') => top += 1,
                    Key::PageUp => top = top.saturating_sub(page),
                    Key::PageDown | Key::Char(' ') => top += page,
                    Key::Home => top = 0,
                    Key::End => top = lines.len(),
                    Key::Left => left = left.saturating_sub(10),
                    Key::Right => left += 10,
                    Key::Esc | Key::Enter | Key::Char('q') | Key::Ctrl('c') => {
                        if let Some(id) = back {
                            self.overlay = Overlay::Export(id);
                        }
                        return;
                    }
                    _ => {}
                }
                top = top.min(lines.len().saturating_sub(1));
                self.overlay = Overlay::Text {
                    title,
                    lines,
                    top,
                    left,
                    back,
                };
            }
            Overlay::Ask(question) => {
                if matches!(key, Key::Enter | Key::Char('y')) {
                    match question {
                        Question::Quit => self.leave(),
                        Question::Close(id) => self.finish(id),
                    }
                }
            }
            Overlay::Export(id) => match key {
                Key::Char('c') => self.export(id, Out::Copy),
                Key::Char('f') => self.export(id, Out::File),
                Key::Char('p') => self.export(id, Out::Preview),
                Key::Char('s') => self.summarize(id),
                Key::Char('t') => {
                    self.select(id);
                    self.overlay = Overlay::Line(Line::with("handoff "));
                }
                Key::Esc | Key::Char('q') | Key::Ctrl('c') => {}
                _ => self.overlay = Overlay::Export(id),
            },
            Overlay::Limit(plan) => match key {
                Key::Char('h') => self.hand_off(Then::Replace(plan)),
                Key::Char(c @ '1'..='9') => {
                    let n = c as usize - '1' as usize;
                    let Some(a) = self.agents.get_mut(n).filter(|a| a.alive()) else {
                        self.overlay = Overlay::Limit(plan);
                        return;
                    };
                    let id = a.id;
                    a.then = Some(Plan {
                        place: Place::Instead(id),
                        ..plan
                    });
                    self.finish(id);
                }
                Key::Esc | Key::Char('q') | Key::Ctrl('c') => {}
                _ => self.overlay = Overlay::Limit(plan),
            },
        }
    }
    /// The key after the prefix key.
    fn menu(&mut self, key: Key) {
        let to = |dx, dy| {
            let panes = self.panes();
            neighbour(&panes, self.focus, (dx, dy))
        };
        let next = match key {
            Key::Left => to(-1, 0),
            Key::Right => to(1, 0),
            Key::Up => to(0, -1),
            Key::Down => to(0, 1),
            Key::Tab => {
                let at = self.agents.iter().position(|a| a.id == self.focus);
                let n = at.map_or(0, |n| n + 1) % self.agents.len().max(1);
                self.agents.get(n).map(|a| a.id)
            }
            Key::Char(c @ '1'..='9') => {
                let n = c as usize - '1' as usize;
                self.agents.get(n).map(|a| a.id)
            }
            Key::PageUp | Key::PageDown => {
                if let Some(engine) = self.agent(self.focus).and_then(|a| a.engine.as_ref()) {
                    engine.page(key == Key::PageUp);
                    // More pages may follow.
                    self.overlay = Overlay::Menu;
                }
                None
            }
            _ => None,
        };
        if let Some(id) = next {
            return self.select(id);
        }
        let command = match key {
            Key::Char('/' | ':') => {
                self.overlay = Overlay::Line(Line::default());
                return;
            }
            Key::Char('v') => Command::Split(Some(Split::Beside), vec![]),
            Key::Char('s') => Command::Split(Some(Split::Below), vec![]),
            Key::Char('z') => Command::Zoom,
            Key::Char('x') => Command::Close,
            Key::Char('h') => {
                match self.work(self.focus) {
                    Some(_) => self.overlay = Overlay::Export(self.focus),
                    None => self.say("there is no agent to hand off from"),
                }
                return;
            }
            Key::Char('r') => Command::Rotate,
            Key::Char('?') => Command::Help,
            Key::Char('q') => Command::Quit,
            _ => return,
        };
        self.perform(command);
    }

    fn draw(&mut self) -> Result<()> {
        self.redraw = false;
        for a in &mut self.agents {
            if a.engine.as_ref().is_some_and(Engine::changed) {
                a.scan.get_or_insert_with(|| Instant::now() + SCAN);
            }
        }
        let mut screen = std::mem::replace(&mut self.screen, Screen::none());
        let result = screen.frame(|buffer| view::draw(self, buffer));
        self.screen = screen;
        self.drawn = Some(Instant::now());
        result
    }
}
/// What an agent of a pane works on.
struct Work {
    cfg: Config,
    kind: Option<HarnessKind>,
    name: String,
    workdir: PathBuf,
    since: i64,
}
impl Work {
    fn packet(&self, goal: Option<&str>) -> Result<(hub_store::Store, hub_handoff::Packet)> {
        let db = hub_store::Store::open(&self.cfg.home)?;
        let session = match self.kind {
            Some(k) => hub_handoff::session_in(&db, &self.cfg, k, &self.workdir, self.since)?,
            None => None,
        };
        // Without a log of the agent, the state of the project is still useful.
        let other = format!("Continue the work that {} did here", self.name);
        let mut request = hub_handoff::Request {
            goal: goal.or(session.is_none().then_some(&other)),
            session,
            root: self.workdir.clone(),
            only_root: false,
        };
        let (packet, _) = hub_handoff::current(&db, &self.cfg, &mut request)?;
        Ok((db, packet))
    }
    fn shadow(&self) -> Result<()> {
        let db = hub_store::Store::open(&self.cfg.home)?;
        let session = match self.kind {
            Some(k) => hub_handoff::session_in(&db, &self.cfg, k, &self.workdir, self.since)?,
            None => None,
        };
        if let Some(s) = &session {
            hub_handoff::refresh(&db, s)?;
        }
        let session = session.map_or(Ok(None), |s| db.session(&s.id))?;
        hub_handoff::shadow(&db, &self.cfg, session, &self.workdir, hub_store::millis())?;
        Ok(())
    }
    /// Returns a text and what to say about it.
    fn export(&self, out: Out) -> Result<(String, String)> {
        let (_, packet) = self.packet(None)?;
        let size = hub_handoff::tokens(&packet.text);
        let name = &self.name;
        if out == Out::Preview {
            let text = packet
                .text
                .replace(hub_handoff::PLACE, "a saved handoff has it");
            return Ok((text, format!("Handoff of {name}, about {size} tokens")));
        }
        let mut diff = None;
        if out == Out::File || packet.diff.is_some() {
            let saved = hub_handoff::save_file(&self.cfg, &packet)?;
            if out == Out::File {
                return Ok((String::new(), format!("saved {}", saved.path.display())));
            }
            diff = saved.diff;
        }
        let whole = hub_handoff::whole(diff.as_deref());
        let text = packet.text.replace(hub_handoff::PLACE, &whole);
        let said = format!("the handoff of {name} is on the clipboard, about {size} tokens");
        // The terminal is asked where the clipboard of this Mac is not the one of the user.
        let remote = std::env::var_os("SSH_CONNECTION").is_some();
        let done = !remote && hub_handoff::copy(&text).is_ok();
        Ok((if done { String::new() } else { text }, said))
    }
}
/// The words that start the same agent again without its first prompt.
fn options(words: &[String]) -> Vec<String> {
    let mut out = vec![words[0].clone()];
    let mut rest = words[1..].iter().peekable();
    while let Some(word) = rest.next().filter(|w| w.starts_with("--") && *w != "--") {
        out.push(word.clone());
        let own = ["--auth", "--profile", "--net", "--add-dir", "--allow-read"];
        if own.contains(&word.as_str())
            && let Some(value) = rest.next()
        {
            out.push(value.clone());
        }
    }
    out
}
/// Runs an agent until it ends or has to stop. The relay lives as long.
async fn supervise(
    id: u32,
    launch: Launch,
    size: Winsize,
    mut stopped: oneshot::Receiver<()>,
    events: &mpsc::UnboundedSender<Event>,
) -> Result<Option<Ended>> {
    let (cfg, harness, since) = (
        launch.cfg.clone(),
        launch.harness.clone(),
        hub_schema::now(),
    );
    let start = move || -> Result<Attached> {
        let mut env = vec![
            ("TERM", Some("xterm-256color")),
            ("COLORTERM", Some("truecolor")),
            ("TERM_PROGRAM", Some("agenthub")),
            ("TERM_PROGRAM_VERSION", Some(env!("CARGO_PKG_VERSION"))),
        ];
        env.extend(TERMINALS.iter().map(|name| (*name, None)));
        hub_acp::attach(&launch.cfg, &launch.harness, launch.args, size, &env)
    };
    let attached = tokio::task::spawn_blocking(start)
        .await
        .context("the start of the agent failed")??;
    let Attached {
        mut lease,
        screen,
        meter,
        relay: _relay,
    } = attached;
    let tell = events.clone();
    let watched = Watched {
        cfg,
        harness,
        workdir: lease.workdir.clone(),
        since,
        meter: meter.clone(),
    };
    let watcher = sense::watch(watched, move |sensed| {
        let _ = tell.send(Event::Sensed(id, sensed));
    });
    let _ = events.send(Event::Started(
        id,
        Box::new(Started {
            screen,
            meter,
            soft_mb: lease.budget.soft_limit_mb,
            workdir: lease.workdir.clone(),
        }),
    ));
    let ended = tokio::select! {
        ended = lease.wait() => Some(ended?),
        // Also when the workspace itself is gone.
        _ = &mut stopped => None,
    };
    watcher.abort();
    lease.stop().await?;
    Ok(ended)
}
