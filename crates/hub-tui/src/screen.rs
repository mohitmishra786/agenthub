//! The terminal around the workspace: its mode, and drawing without flicker.
use crate::engine::{Wishes, guarded};
use anyhow::Result;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use ratatui_core::{backend::Backend, buffer::Buffer, layout::Rect, style::Modifier};
use ratatui_crossterm::CrosstermBackend;
use rustix::termios::{OptionalActions, QueueSelector, Termios, tcflush, tcgetattr, tcsetattr};
use std::{
    io::{ErrorKind, Write},
    os::fd::AsFd,
    sync::{
        Mutex, Once,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

/// The mode of the terminal before the workspace.
static SAVED: Mutex<Option<Termios>> = Mutex::new(None);
/// The keyboard protocol of kitty has a stack with an entry of ours.
static KITTY: AtomicBool = AtomicBool::new(false);

/// Writes to the terminal, which may be slow or not block.
fn put(mut bytes: &[u8]) {
    let mut out = std::io::stdout().lock();
    while !bytes.is_empty() {
        match out.write(bytes) {
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                let mut fds = [PollFd::new(out.as_fd(), PollFlags::POLLOUT)];
                let _ = poll(&mut fds, PollTimeout::NONE);
            }
            // The terminal is gone. Its hangup ends the workspace.
            Err(_) => return,
        }
    }
    let _ = out.flush();
}
/// Gives the terminal back as it was. Does nothing the second time.
pub fn restore() {
    let saved = SAVED.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(saved) = saved else { return };
    let mut text = String::from("\x1b[?2026l\x1b[0m");
    for mode in [1000, 1002, 1003, 1004, 1006, 2004, 1] {
        text.push_str(&format!("\x1b[?{mode}l"));
    }
    if KITTY.swap(false, Relaxed) {
        text.push_str("\x1b[<1u");
    }
    text.push_str("\x1b>\x1b[0 q\x1b[?25h\x1b[?1049l");
    put(text.as_bytes());
    let input = std::io::stdin();
    // Mouse events that are still on their way would appear in the shell.
    let _ = tcflush(&input, QueueSelector::IFlush);
    let _ = tcsetattr(&input, OptionalActions::Now, &saved);
}
/// Restores the terminal before the message of a panic, unless only a pane is hit.
fn hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let next = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !guarded() {
                restore();
                next(info);
            }
        }));
    });
}

pub struct Screen {
    /// What the terminal shows.
    shown: Buffer,
    next: Buffer,
    out: Vec<u8>,
    modes: Wishes,
    mouse: bool,
    real: bool,
}
impl Screen {
    pub fn open((width, height): (u16, u16), mouse: bool) -> Result<Self> {
        hook();
        crossterm::style::force_color_output(true);
        let area = Rect::new(0, 0, width, height);
        let mut screen = Self {
            shown: Buffer::empty(area),
            next: Buffer::empty(area),
            out: vec![],
            modes: Wishes::default(),
            mouse,
            real: true,
        };
        screen.enter()?;
        Ok(screen)
    }
    /// Stands in for the real one while that is in use.
    pub fn none() -> Self {
        Self {
            shown: Buffer::default(),
            next: Buffer::default(),
            out: vec![],
            modes: Wishes::default(),
            mouse: false,
            real: false,
        }
    }
    /// Takes the terminal, also after another program had it.
    pub fn enter(&mut self) -> Result<()> {
        let input = std::io::stdin();
        let mut raw = {
            let mut saved = SAVED.lock().unwrap_or_else(|e| e.into_inner());
            match &*saved {
                Some(mode) => mode.clone(),
                None => saved.insert(tcgetattr(&input)?).clone(),
            }
        };
        // Also turns the signals of keys off, such as the one of Ctrl+\.
        raw.make_raw();
        tcsetattr(&input, OptionalActions::Now, &raw)?;
        self.out
            .extend_from_slice(b"\x1b[?1049h\x1b[H\x1b[2J\x1b[?2004h\x1b[?1004h");
        if self.mouse {
            self.out.extend_from_slice(b"\x1b[?1000h\x1b[?1006h");
        }
        // Colours and the keyboard protocol. Terminals ignore what they do not know.
        self.out
            .extend_from_slice(b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b[?u");
        self.modes = Wishes::default();
        self.redraw();
        Ok(())
    }
    pub fn kitty(&mut self) {
        if !KITTY.swap(true, Relaxed) {
            self.out.extend_from_slice(b"\x1b[>0u");
        }
    }
    pub fn resize(&mut self, (width, height): (u16, u16)) {
        self.next.resize(Rect::new(0, 0, width, height));
        self.redraw();
    }
    /// Draws every cell the next time. Nothing is cleared before, which would flicker.
    fn redraw(&mut self) {
        let mut unknown = ratatui_core::buffer::Cell::default();
        // No pane draws this.
        unknown.modifier = Modifier::RAPID_BLINK;
        self.shown = Buffer::filled(self.next.area, unknown);
    }
    /// Text for the terminal itself, such as a bell.
    pub fn pass(&mut self, text: &str) {
        self.out.extend_from_slice(text.as_bytes());
    }
    /// Puts text on the clipboard, if the terminal allows that.
    pub fn copy(&mut self, text: &str) {
        let copy = crossterm::clipboard::CopyToClipboard::to_clipboard_from(text);
        let _ = crossterm::queue!(self.out, copy);
    }
    /// Draws one frame, and only what changed.
    pub fn frame(&mut self, draw: impl FnOnce(&mut Buffer) -> Wishes) -> Result<()> {
        self.next.reset();
        let wishes = draw(&mut self.next);
        self.modes(wishes);
        let mut changes = self.shown.diff_iter(&self.next).peekable();
        let mut frame = vec![];
        if changes.peek().is_some() {
            frame.extend_from_slice(b"\x1b[?2026h\x1b[?25l");
            CrosstermBackend::new(&mut frame).draw(changes)?;
        }
        let drawn = !frame.is_empty();
        if drawn || wishes.cursor != self.modes.cursor {
            match wishes.cursor {
                Some((x, y)) => frame
                    .extend_from_slice(format!("\x1b[{};{}H\x1b[?25h", y + 1, x + 1).as_bytes()),
                None => frame.extend_from_slice(b"\x1b[?25l"),
            }
        }
        if drawn {
            frame.extend_from_slice(b"\x1b[?2026l");
        }
        self.modes = wishes;
        self.out.append(&mut frame);
        std::mem::swap(&mut self.shown, &mut self.next);
        if !self.out.is_empty() {
            put(&self.out);
            self.out.clear();
        }
        Ok(())
    }
    /// Brings the terminal into the mode of the pane that has the focus.
    fn modes(&mut self, new: Wishes) {
        let old = self.modes;
        let switch = |on: bool| if on { 'h' } else { 'l' };
        let mut text = String::new();
        if new.app_cursor != old.app_cursor {
            text.push_str(&format!("\x1b[?1{}", switch(new.app_cursor)));
        }
        if new.app_keypad != old.app_keypad {
            text.push_str(if new.app_keypad { "\x1b=" } else { "\x1b>" });
        }
        if new.kitty != old.kitty && KITTY.load(Relaxed) {
            text.push_str(&format!("\x1b[={};1u", new.kitty));
        }
        if new.shape != old.shape {
            text.push_str(&format!("\x1b[{} q", new.shape));
        }
        if self.mouse && new.motion != old.motion {
            // In most terminals, these replace each other.
            if old.motion > 0 {
                text.push_str(&format!("\x1b[?{}l\x1b[?1000h", old.motion));
            }
            if new.motion > 0 {
                text.push_str(&format!("\x1b[?{}h", new.motion));
            }
        }
        self.out.extend_from_slice(text.as_bytes());
    }
}
impl Drop for Screen {
    fn drop(&mut self) {
        if self.real {
            restore();
        }
    }
}
