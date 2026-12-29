//! The screen of one agent. A thread reads the terminal of the agent and another one
//! writes to it, so an agent that floods or ignores its terminal delays nobody else.
use crate::{input::Mouse, layout::Area};
use alacritty_terminal::{
    event::{Event, EventListener, WindowSize},
    grid::{Dimensions, Scroll},
    index::{Column, Line},
    term::{Config, Term, TermMode, cell::Flags},
    vte::ansi::{Color as Paint, CursorShape, NamedColor, Processor, Rgb},
};
use anyhow::Result;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use ratatui_core::{
    buffer::Buffer,
    style::{Color, Modifier},
};
use rustix::termios::{Winsize, tcsetwinsize};
use std::{
    cell::Cell,
    fs::File,
    io::{ErrorKind, Read, Write},
    os::fd::{AsFd, OwnedFd},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use unicode_width::UnicodeWidthStr;

/// An agent without output for this long does nothing.
const QUIET: Duration = Duration::from_millis(1200);
/// Agents that nobody sees are looked at only this often.
const HIDDEN: Duration = Duration::from_millis(250);

thread_local!(static GUARDED: Cell<bool> = const { Cell::new(false) });
/// Whether a panic of this thread is caught and affects a single pane.
pub fn guarded() -> bool {
    GUARDED.get()
}
/// Runs code of the terminal engine, which panics on some rare output.
fn guard<T>(run: impl FnOnce() -> T) -> Option<T> {
    GUARDED.set(true);
    let result = catch_unwind(AssertUnwindSafe(run)).ok();
    GUARDED.set(false);
    result
}

/// What the terminal around the workspace can do, and what panes ask of it.
#[derive(Default)]
pub struct Outer {
    pub wake: Notify,
    pub truecolor: bool,
    pub kitty: AtomicBool,
    /// Text and background colour, with a bit above them once they are known.
    colors: [AtomicU32; 2],
    asked: Mutex<Vec<Asked>>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Asked {
    Bell(u32),
    Copy(String),
    /// The screen of this pane was lost.
    Reset(u32),
}
impl Outer {
    pub fn new(truecolor: bool) -> Self {
        Self {
            truecolor,
            ..Default::default()
        }
    }
    pub fn set_color(&self, which: u8, [r, g, b]: [u8; 3]) {
        let value = u32::from_be_bytes([1, r, g, b]);
        self.colors[usize::from(which == 11)].store(value, Relaxed);
    }
    fn color(&self, n: usize) -> Option<Rgb> {
        let [known, r, g, b] = self.colors[n].load(Relaxed).to_be_bytes();
        (known == 1).then_some(Rgb { r, g, b })
    }
    fn ask(&self, what: Asked) {
        let mut asked = self.asked.lock().unwrap();
        // A program could ring forever.
        if asked.len() < 32 {
            asked.push(what);
        }
    }
    pub fn asked(&self) -> Vec<Asked> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }
}

/// Answers the questions of an agent about its terminal.
struct Proxy {
    id: u32,
    replies: mpsc::Sender<Vec<u8>>,
    outer: Arc<Outer>,
    size: Arc<Mutex<Winsize>>,
}
impl EventListener for Proxy {
    fn send_event(&self, event: Event) {
        let reply = match event {
            Event::PtyWrite(text) => text,
            Event::ColorRequest(index, format) => {
                let rgb = match index {
                    256 | 258 => self.outer.color(0),
                    257 => self.outer.color(1),
                    n => u8::try_from(n).ok().map(indexed),
                };
                match rgb {
                    Some(rgb) => format(rgb),
                    None => return,
                }
            }
            Event::TextAreaSizeRequest(format) => {
                let size = *self.size.lock().unwrap();
                if size.ws_xpixel == 0 {
                    return;
                }
                format(WindowSize {
                    num_lines: size.ws_row,
                    num_cols: size.ws_col,
                    cell_width: size.ws_xpixel / size.ws_col.max(1),
                    cell_height: size.ws_ypixel / size.ws_row.max(1),
                })
            }
            Event::ClipboardStore(_, text) => return self.outer.ask(Asked::Copy(text)),
            Event::Bell => return self.outer.ask(Asked::Bell(self.id)),
            _ => return,
        };
        let _ = self.replies.send(reply.into_bytes());
    }
}

/// Tells work from a blinking cursor or an echo by the rhythm of the output.
#[derive(Default)]
struct Rhythm {
    start: Option<Instant>,
    /// The last four moments with output.
    beats: [Option<Instant>; 4],
}
impl Rhythm {
    fn beat(&mut self, now: Instant) {
        let last = self.beats[3];
        // Parts of the same output.
        if last.is_some_and(|t| now - t < Duration::from_millis(30)) {
            return;
        }
        if last.is_none_or(|t| now - t >= QUIET) {
            self.start = Some(now);
            self.beats = [None; 4];
        }
        self.beats.rotate_left(1);
        self.beats[3] = Some(now);
    }
    /// Until when the agent counts as working, unless there is more output.
    fn until(&self) -> Option<Instant> {
        let (start, first, last) = (self.start?, self.beats[0]?, self.beats[3]?);
        let steady = last - first < Duration::from_millis(1400);
        (steady && last - start > Duration::from_millis(400)).then_some(last + QUIET)
    }
}

struct Inner {
    term: Term<Proxy>,
    parser: Processor,
    rhythm: Rhythm,
}
struct Shared {
    id: u32,
    inner: Mutex<Inner>,
    /// There is something to draw.
    dirty: AtomicBool,
    visible: AtomicBool,
    /// Output until this moment, in milliseconds since `born`, answers the user.
    echo: AtomicU64,
    born: Instant,
    outer: Arc<Outer>,
    replies: mpsc::Sender<Vec<u8>>,
    size: Arc<Mutex<Winsize>>,
    lines: usize,
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Panics are caught inside, so this only happens after one of our own.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn build(&self) -> Term<Proxy> {
        let size = *self.size.lock().unwrap();
        let config = Config {
            scrolling_history: self.lines,
            kitty_keyboard: self.outer.kitty.load(Relaxed),
            ..Default::default()
        };
        let proxy = Proxy {
            id: self.id,
            replies: self.replies.clone(),
            outer: self.outer.clone(),
            size: self.size.clone(),
        };
        Term::new(config, &Cells::from(size), proxy)
    }
    /// Uses the engine. If it fails, the pane gets a new one in the same mode.
    fn with<T>(&self, inner: &mut Inner, run: impl FnOnce(&mut Inner) -> T) -> Option<T> {
        let result = guard(|| run(inner));
        if result.is_none() {
            let modes = modes(*inner.term.mode());
            inner.parser = Processor::new();
            inner.term = self.build();
            let Inner { term, parser, .. } = inner;
            guard(|| parser.advance(term, modes.as_bytes()));
            self.outer.ask(Asked::Reset(self.id));
        }
        result
    }
    fn output(&self, bytes: &[u8]) {
        let now = Instant::now();
        let mut inner = self.lock();
        self.with(&mut inner, |i| i.parser.advance(&mut i.term, bytes));
        if (now - self.born).as_millis() as u64 >= self.echo.load(Relaxed) {
            inner.rhythm.beat(now);
        }
    }
    /// The output up to here may be drawn.
    fn changed(&self, last: &mut Instant) {
        self.dirty.store(true, Relaxed);
        if self.visible.load(Relaxed) || last.elapsed() > HIDDEN {
            *last = Instant::now();
            self.outer.wake.notify_one();
        }
    }
    fn read(&self, mut terminal: File) {
        let mut buffer = vec![0; 64 * 1024];
        let mut last = self.born;
        loop {
            // An agent that began a frame and does not finish it must not hide the rest.
            let due = self.lock().parser.sync_timeout().sync_timeout();
            if let Some(due) = due {
                let wait = due.saturating_duration_since(Instant::now());
                let wait = PollTimeout::try_from(wait + Duration::from_millis(1));
                let mut fds = [PollFd::new(terminal.as_fd(), PollFlags::POLLIN)];
                if poll(&mut fds, wait.unwrap_or(PollTimeout::ZERO)) == Ok(0) {
                    let mut inner = self.lock();
                    self.with(&mut inner, |i| i.parser.stop_sync(&mut i.term));
                    drop(inner);
                    self.changed(&mut last);
                    continue;
                }
            }
            match terminal.read(&mut buffer) {
                Ok(n @ 1..) => {
                    self.output(&buffer[..n]);
                    self.changed(&mut last);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                // The agent has let go of the terminal.
                _ => break,
            }
        }
        self.dirty.store(true, Relaxed);
        self.outer.wake.notify_one();
    }
}
/// Sequences that bring a new engine into the mode of the old one.
fn modes(mode: TermMode) -> String {
    let mut out = String::new();
    for (flag, code) in [
        (TermMode::ALT_SCREEN, 1049),
        (TermMode::APP_CURSOR, 1),
        (TermMode::BRACKETED_PASTE, 2004),
        (TermMode::FOCUS_IN_OUT, 1004),
        (TermMode::MOUSE_REPORT_CLICK, 1000),
        (TermMode::MOUSE_DRAG, 1002),
        (TermMode::MOUSE_MOTION, 1003),
        (TermMode::SGR_MOUSE, 1006),
    ] {
        if mode.contains(flag) {
            out.push_str(&format!("\x1b[?{code}h"));
        }
    }
    if !mode.contains(TermMode::SHOW_CURSOR) {
        out.push_str("\x1b[?25l");
    }
    if kitty(mode) > 0 {
        out.push_str(&format!("\x1b[>{}u", kitty(mode)));
    }
    out
}
/// The flags of the keyboard protocol of kitty.
fn kitty(mode: TermMode) -> u8 {
    [
        TermMode::DISAMBIGUATE_ESC_CODES,
        TermMode::REPORT_EVENT_TYPES,
        TermMode::REPORT_ALTERNATE_KEYS,
        TermMode::REPORT_ALL_KEYS_AS_ESC,
        TermMode::REPORT_ASSOCIATED_TEXT,
    ]
    .iter()
    .enumerate()
    .map(|(n, flag)| u8::from(mode.contains(*flag)) << n)
    .sum()
}

struct Cells(usize, usize);
impl From<Winsize> for Cells {
    fn from(size: Winsize) -> Self {
        // The engine cannot be smaller.
        Self(size.ws_col.max(2).into(), size.ws_row.max(1).into())
    }
}
impl Dimensions for Cells {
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

/// What the terminal around a pane has to do while the pane has the focus.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Wishes {
    /// Where the cursor is on the whole screen, if the agent shows it.
    pub cursor: Option<(u16, u16)>,
    /// Parameter of DECSCUSR.
    pub shape: u8,
    pub app_cursor: bool,
    pub app_keypad: bool,
    pub kitty: u8,
    /// 1002 or 1003, if clicks are not enough.
    pub motion: u16,
}
pub struct Engine {
    shared: Arc<Shared>,
    input: mpsc::Sender<Vec<u8>>,
    terminal: OwnedFd,
}
impl Engine {
    pub fn new(
        id: u32,
        terminal: OwnedFd,
        size: Winsize,
        lines: usize,
        outer: Arc<Outer>,
    ) -> Result<Self> {
        let (input, bytes) = mpsc::channel::<Vec<u8>>();
        let size = Arc::new(Mutex::new(size));
        let proxy = Proxy {
            id,
            replies: input.clone(),
            outer: outer.clone(),
            size: size.clone(),
        };
        let term = Term::new(Config::default(), &Cells(2, 1), proxy);
        let shared = Arc::new(Shared {
            id,
            inner: Mutex::new(Inner {
                term,
                parser: Processor::new(),
                rhythm: Rhythm::default(),
            }),
            dirty: AtomicBool::new(true),
            visible: AtomicBool::new(true),
            echo: AtomicU64::new(0),
            born: Instant::now(),
            outer,
            replies: input.clone(),
            size,
            lines,
        });
        let term = shared.build();
        shared.lock().term = term;
        let (reader, mut writer) = (terminal.try_clone()?, File::from(terminal.try_clone()?));
        let screen = shared.clone();
        thread::Builder::new()
            .name("pane-reader".into())
            .spawn(move || screen.read(reader.into()))?;
        thread::Builder::new()
            .name("pane-writer".into())
            .spawn(move || {
                while let Ok(bytes) = bytes.recv() {
                    if writer.write_all(&bytes).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            shared,
            input,
            terminal,
        })
    }
    /// What follows within this time is a reaction to the user and no work.
    fn expect_echo(&self, time: Duration) {
        let until = self.shared.born.elapsed() + time;
        self.shared
            .echo
            .fetch_max(until.as_millis() as u64, Relaxed);
    }
    fn mode(&self) -> TermMode {
        *self.shared.lock().term.mode()
    }
    /// Keys, exactly as the terminal sent them.
    pub fn send(&self, bytes: Vec<u8>) {
        self.expect_echo(Duration::from_millis(150));
        let _ = self.input.send(bytes);
        self.scroll(Scroll::Bottom);
    }
    /// The prefix key itself, in the encoding that the agent asked for.
    pub fn send_control(&self, byte: u8) {
        let bytes = if self.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES) {
            let key = u32::from(byte | 0x40);
            let key = char::from_u32(key).unwrap_or('\\').to_ascii_lowercase();
            format!("\x1b[{};5u", u32::from(key)).into_bytes()
        } else {
            vec![byte]
        };
        self.send(bytes);
    }
    pub fn paste(&self, text: &[u8]) {
        let text = String::from_utf8_lossy(text);
        let text = if self.mode().contains(TermMode::BRACKETED_PASTE) {
            // Nothing in the text may end it early.
            format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', ""))
        } else {
            text.replace("\r\n", "\r").replace('\n', "\r")
        };
        self.send(text.into_bytes());
    }
    pub fn focus(&self, focused: bool) {
        if self.mode().contains(TermMode::FOCUS_IN_OUT) {
            self.expect_echo(Duration::from_millis(500));
            let text: &[u8] = if focused { b"\x1b[I" } else { b"\x1b[O" };
            let _ = self.input.send(text.to_vec());
        }
    }
    /// Passes the mouse on, with the position inside of the pane, or scrolls.
    pub fn mouse(&self, m: Mouse) {
        let mode = self.mode();
        let moves = m.code & 32 != 0;
        let wanted = if moves {
            let held = m.code & 3 != 3;
            mode.contains(TermMode::MOUSE_MOTION) || held && mode.contains(TermMode::MOUSE_DRAG)
        } else {
            mode.intersects(TermMode::MOUSE_MODE)
        };
        if wanted {
            self.expect_echo(Duration::from_millis(150));
            let (x, y) = (m.x + 1, m.y + 1);
            let bytes = if mode.contains(TermMode::SGR_MOUSE) {
                let end = if m.release { 'm' } else { 'M' };
                format!("\x1b[<{};{x};{y}{end}", m.code).into_bytes()
            } else {
                let code = if m.release { m.code | 3 } else { m.code };
                let byte = |n: u16| u8::try_from(n + 32).unwrap_or(255);
                vec![0x1b, b'[', b'M', byte(code), byte(x), byte(y)]
            };
            let _ = self.input.send(bytes);
        } else if let Some(up) = m.wheel() {
            if !mode.contains(TermMode::ALT_SCREEN) {
                self.scroll(Scroll::Delta(3 * up));
            } else if mode.contains(TermMode::ALTERNATE_SCROLL) {
                let start = if mode.contains(TermMode::APP_CURSOR) {
                    "\x1bO"
                } else {
                    "\x1b["
                };
                let key = format!("{start}{}", if up > 0 { 'A' } else { 'B' });
                let _ = self.input.send(key.repeat(3).into_bytes());
            }
        }
    }
    pub fn page(&self, up: bool) {
        self.scroll(if up { Scroll::PageUp } else { Scroll::PageDown });
    }
    fn scroll(&self, how: Scroll) {
        let mut inner = self.shared.lock();
        let before = inner.term.grid().display_offset();
        if matches!(how, Scroll::Bottom) && before == 0 {
            return;
        }
        self.shared.with(&mut inner, |i| i.term.scroll_display(how));
        self.shared.dirty.store(true, Relaxed);
    }
    pub fn resize(&self, size: Winsize) {
        if std::mem::replace(&mut *self.shared.size.lock().unwrap(), size) == size {
            return;
        }
        self.expect_echo(Duration::from_millis(500));
        let mut inner = self.shared.lock();
        self.shared
            .with(&mut inner, |i| i.term.resize(Cells::from(size)));
        drop(inner);
        self.shared.dirty.store(true, Relaxed);
        let _ = tcsetwinsize(&self.terminal, size);
    }
    /// Makes the agent draw everything again.
    pub fn refresh(&self) {
        let size = *self.shared.size.lock().unwrap();
        let smaller = Winsize {
            ws_row: size.ws_row.saturating_sub(1).max(1),
            ..size
        };
        let _ = tcsetwinsize(&self.terminal, smaller);
        let _ = tcsetwinsize(&self.terminal, size);
    }
    pub fn show(&self, visible: bool) {
        self.shared.visible.store(visible, Relaxed);
    }
    /// The text on the screen, for messages that are in no log.
    pub fn text(&self) -> String {
        let inner = self.shared.lock();
        let grid = inner.term.grid();
        let mut out = String::new();
        for line in 0..grid.screen_lines() as i32 {
            let row = &grid[alacritty_terminal::index::Line(line)];
            let start = out.len();
            out.extend((0..grid.columns()).map(|c| row[alacritty_terminal::index::Column(c)].c));
            out.truncate(start + out[start..].trim_end().len());
            out.push('\n');
        }
        out
    }
    /// Until when the agent counts as working.
    pub fn working(&self) -> Option<Instant> {
        let until = self.shared.lock().rhythm.until();
        until.filter(|t| *t > Instant::now())
    }
    /// Whether the screen changed since the last call.
    pub fn changed(&self) -> bool {
        self.shared.dirty.swap(false, Relaxed)
    }
    pub fn draw(&self, buffer: &mut Buffer, area: Area) -> Wishes {
        let mut inner = self.shared.lock();
        let truecolor = self.shared.outer.truecolor;
        let drawn = self
            .shared
            .with(&mut inner, |i| paint(&i.term, buffer, area, truecolor));
        drawn.unwrap_or_default()
    }
}
fn paint(term: &Term<Proxy>, buffer: &mut Buffer, area: Area, truecolor: bool) -> Wishes {
    let (grid, colors) = (term.grid(), term.colors());
    let offset = grid.display_offset() as i32;
    let (columns, lines) = (grid.columns() as u16, grid.screen_lines() as u16);
    let color = |c: Paint| match c {
        Paint::Named(NamedColor::Foreground | NamedColor::BrightForeground) => {
            colors[NamedColor::Foreground].map_or(Color::Reset, |c| rgb(c, truecolor))
        }
        Paint::Named(NamedColor::Background) => {
            colors[NamedColor::Background].map_or(Color::Reset, |c| rgb(c, truecolor))
        }
        Paint::Named(c) => match c as usize {
            n @ 0..16 => colors[n].map_or(Color::Indexed(n as u8), |c| rgb(c, truecolor)),
            n @ 259..267 => Color::Indexed((n - 259) as u8),
            _ => Color::Reset,
        },
        Paint::Indexed(n) => {
            colors[usize::from(n)].map_or(Color::Indexed(n), |c| rgb(c, truecolor))
        }
        Paint::Spec(c) => rgb(c, truecolor),
    };
    let mut text = String::new();
    for y in 0..area.height.min(lines) {
        let row = &grid[Line(i32::from(y) - offset)];
        for x in 0..area.width.min(columns) {
            let from = &row[Column(x.into())];
            let Some(to) = buffer.cell_mut((area.x + x, area.y + y)) else {
                continue;
            };
            let flags = from.flags;
            to.fg = color(from.fg);
            to.bg = color(from.bg);
            to.modifier = modifier(flags);
            if let Some(extra) = from.underline_color() {
                to.underline_color = color(extra);
            }
            let wide = flags.contains(Flags::WIDE_CHAR);
            if flags.intersects(Flags::HIDDEN | Flags::WIDE_CHAR_SPACER)
                || from.c.is_control()
                || wide && x + 1 == area.width
            {
                to.set_symbol(" ");
                continue;
            }
            match from.zerowidth().filter(|z| !z.is_empty()) {
                None => {
                    to.set_char(from.c);
                }
                Some(marks) => {
                    text.clear();
                    text.push(from.c);
                    text.extend(marks);
                    // The terminal would join or widen what is counted as separate
                    // cells here, and everything after it would shift.
                    if marks.contains(&'\u{200d}') || text.width() != 1 + usize::from(wide) {
                        to.set_char(from.c);
                    } else {
                        to.set_symbol(&text);
                    }
                }
            }
        }
    }
    let mode = *term.mode();
    let point = grid.cursor.point;
    let (x, y) = (point.column.0 as u16, point.line.0 as u16);
    let style = term.cursor_style();
    let shape = match style.shape {
        CursorShape::Underline => 4,
        CursorShape::Beam => 6,
        _ => 2,
    } - u8::from(style.blinking);
    Wishes {
        cursor: (mode.contains(TermMode::SHOW_CURSOR)
            && offset == 0
            && x < area.width
            && y < area.height)
            .then_some((area.x + x, area.y + y)),
        shape: if style == Default::default() {
            0
        } else {
            shape
        },
        app_cursor: mode.contains(TermMode::APP_CURSOR),
        app_keypad: mode.contains(TermMode::APP_KEYPAD),
        kitty: kitty(mode),
        motion: if mode.contains(TermMode::MOUSE_MOTION) {
            1003
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            1002
        } else {
            0
        },
    }
}
fn modifier(flags: Flags) -> Modifier {
    let mut out = Modifier::empty();
    for (flag, m) in [
        (Flags::BOLD, Modifier::BOLD),
        (Flags::DIM, Modifier::DIM),
        (Flags::ITALIC, Modifier::ITALIC),
        (Flags::INVERSE, Modifier::REVERSED),
        (Flags::STRIKEOUT, Modifier::CROSSED_OUT),
    ] {
        if flags.contains(flag) {
            out |= m;
        }
    }
    if flags.intersects(Flags::ALL_UNDERLINES) {
        out |= Modifier::UNDERLINED;
    }
    out
}
/// A colour in a form that the terminal knows.
fn rgb(c: Rgb, truecolor: bool) -> Color {
    if truecolor {
        return Color::Rgb(c.r, c.g, c.b);
    }
    let distance = |n: u8| {
        let p = indexed(n);
        let d = |a: u8, b: u8| i32::from(a.abs_diff(b)).pow(2);
        d(p.r, c.r) + d(p.g, c.g) + d(p.b, c.b)
    };
    let step = |v: u8| match v {
        0..48 => 0,
        48..115 => 1,
        _ => (v - 35) / 40,
    };
    let cube = 16 + 36 * step(c.r) + 6 * step(c.g) + step(c.b);
    let mean = (u16::from(c.r) + u16::from(c.g) + u16::from(c.b)) / 3;
    let gray = 232 + (mean.saturating_sub(3) / 10).min(23) as u8;
    Color::Indexed(if distance(gray) < distance(cube) {
        gray
    } else {
        cube
    })
}
/// The usual meaning of the 256 colours.
fn indexed(n: u8) -> Rgb {
    let [r, g, b] = match n {
        0..16 => {
            let on = if n < 8 { 205 } else { 255 };
            match n {
                7 => [229; 3],
                8 => [127; 3],
                _ => [n & 1, n & 2, n & 4].map(|bit| if bit > 0 { on } else { 0 }),
            }
        }
        16..232 => {
            let n = n - 16;
            [n / 36, n / 6 % 6, n % 6].map(|v| if v == 0 { 0 } else { 55 + 40 * v })
        }
        _ => [8 + 10 * (n - 232); 3],
    };
    Rgb { r, g, b }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui_core::layout::Rect;

    const SIZE: Winsize = Winsize {
        ws_row: 4,
        ws_col: 20,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    struct Pane {
        engine: Engine,
        agent: File,
    }
    fn pane(kitty: bool) -> Pane {
        let outer = Arc::new(Outer::new(true));
        outer.kitty.store(kitty, Relaxed);
        let pair = nix::pty::openpty(None, None).unwrap();
        let mut mode = rustix::termios::tcgetattr(&pair.slave).unwrap();
        mode.make_raw();
        rustix::termios::tcsetattr(&pair.slave, rustix::termios::OptionalActions::Now, &mode)
            .unwrap();
        tcsetwinsize(&pair.master, SIZE).unwrap();
        Pane {
            engine: Engine::new(1, pair.master, SIZE, 100, outer).unwrap(),
            agent: File::from(pair.slave),
        }
    }
    impl Pane {
        fn screen(&self) -> (Vec<String>, Wishes, Buffer) {
            let area = Area {
                x: 0,
                y: 0,
                width: SIZE.ws_col,
                height: SIZE.ws_row,
            };
            let mut b = Buffer::empty(Rect::new(0, 0, area.width, area.height));
            let wishes = self.engine.draw(&mut b, area);
            let rows = b.content().chunks(area.width.into());
            let rows = rows.map(|r| r.iter().map(|c| c.symbol()).collect::<String>());
            (rows.map(|r| r.trim_end().into()).collect(), wishes, b)
        }
        fn write(&mut self, text: &str) {
            self.agent.write_all(text.as_bytes()).unwrap();
        }
        fn wait(&self, what: impl Fn(&Self) -> bool) {
            let start = Instant::now();
            while !what(self) {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "{:?}",
                    self.screen().0
                );
                thread::sleep(Duration::from_millis(2));
            }
        }
        fn answer(&mut self, bytes: usize) -> String {
            let mut b = vec![0; bytes];
            self.agent.read_exact(&mut b).unwrap();
            String::from_utf8(b).unwrap()
        }
    }

    #[test]
    fn output_becomes_cells() {
        let mut p = pane(false);
        p.write("\x1b[1;38;2;1;2;3mhi\x1b[0m 漢é\x1b[4;31mx\x1b[0m\x1b[?1h");
        p.wait(|p| p.screen().0[0].contains('x'));
        let (rows, wishes, b) = p.screen();
        assert_eq!(rows[0], "hi 漢 éx");
        let cell = &b[(0, 0)];
        assert_eq!(
            (cell.fg, cell.modifier),
            (Color::Rgb(1, 2, 3), Modifier::BOLD)
        );
        let cell = &b[(6, 0)];
        assert_eq!(
            (cell.fg, cell.modifier),
            (Color::Indexed(1), Modifier::UNDERLINED)
        );
        assert_eq!(wishes.cursor, Some((7, 0)));
        assert!(wishes.app_cursor);
    }
    #[test]
    fn input_reaches_the_agent() {
        let mut p = pane(false);
        p.engine.send(b"\x1b[1;5Cx".to_vec());
        assert_eq!(p.answer(7), "\x1b[1;5Cx");
        p.engine.paste(b"a\nb");
        assert_eq!(p.answer(3), "a\rb");
        p.write("\x1b[?2004h\x1b[?1002h\x1b[?1006h\x1b[c");
        // The agent may ask what the terminal is.
        assert_eq!(p.answer(5), "\x1b[?6c");
        p.engine.paste(b"a\n\x1b[201~b");
        assert_eq!(p.answer(20), "\x1b[200~a\n[201~b\x1b[201~");
        let m = Mouse {
            code: 0,
            x: 2,
            y: 1,
            release: true,
        };
        p.engine.mouse(m);
        assert_eq!(p.answer(9), "\x1b[<0;3;2m");
        // A motion without a button was not asked for.
        p.engine.mouse(Mouse { code: 35, ..m });
        p.engine.send_control(0x1c);
        assert_eq!(p.answer(1), "\x1c");
    }
    #[test]
    fn a_failing_engine_only_loses_its_screen() {
        let mut p = pane(true);
        p.write("\x1b[?2004h");
        // alacritty_terminal 0.26 panics once 4096 keyboard modes are on its stack.
        for _ in 0..4100 {
            p.write("\x1b[>1u");
        }
        p.wait(|p| p.engine.shared.outer.asked().contains(&Asked::Reset(1)));
        p.write("still here");
        p.wait(|p| p.screen().0[0] == "still here");
        assert_eq!(p.screen().1.kitty, 1);
        assert!(p.engine.mode().contains(TermMode::BRACKETED_PASTE));
    }
    #[test]
    fn an_unfinished_frame_is_shown_after_a_while() {
        let mut p = pane(false);
        let start = Instant::now();
        p.write("\x1b[?2026hhalf");
        p.wait(|p| p.screen().0[0] == "half");
        assert!(start.elapsed() >= Duration::from_millis(150));
    }
    #[test]
    fn scrolling_back_and_down_again() {
        let mut p = pane(false);
        for n in 0..20 {
            p.write(&format!("{n}\r\n"));
        }
        p.wait(|p| p.screen().0[2] == "19");
        let wheel = Mouse {
            code: 64,
            x: 0,
            y: 0,
            release: false,
        };
        p.engine.mouse(wheel);
        assert_eq!(p.screen().0[0], "14");
        assert_eq!(p.screen().1.cursor, None);
        p.engine.send(b"x".to_vec());
        assert_eq!(p.screen().0[2], "19");
    }
    #[test]
    fn work_has_a_rhythm() {
        let start = Instant::now();
        let working = |times: &[u64]| {
            let mut r = Rhythm::default();
            for t in times {
                r.beat(start + Duration::from_millis(*t));
            }
            r.until().is_some()
        };
        assert!(working(&[0, 100, 200, 300, 400, 500]));
        assert!(working(&[0, 400, 800, 1200]));
        // One large screen, a blinking cursor, and a single line now and then.
        assert!(!working(&[0, 1, 2, 3, 4, 5, 6, 40]));
        assert!(!working(&[0, 5, 530, 535, 1060, 1065, 1590, 1595, 2120]));
        assert!(!working(&[0, 2000, 4000, 6000, 8000]));
    }
    #[test]
    fn colours_for_older_terminals() {
        let of = |r, g, b| rgb(Rgb { r, g, b }, false);
        assert_eq!(of(255, 0, 0), Color::Indexed(196));
        assert_eq!(of(95, 135, 175), Color::Indexed(67));
        assert_eq!(of(128, 128, 128), Color::Indexed(244));
        assert_eq!(of(255, 255, 255), Color::Indexed(231));
    }
}
