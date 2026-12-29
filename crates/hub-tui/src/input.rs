//! Splits what the terminal sends. Keys go to an agent exactly as they arrive, so that
//! nothing is lost in a translation. Only the key of the workspace, the mouse, pasted
//! text and answers of the terminal are taken out.

/// Part of the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// Keys, in the encoding of the terminal.
    Keys(Vec<u8>),
    /// The key that opens the workspace menu.
    Prefix,
    Paste(Vec<u8>),
    Mouse(Mouse),
    /// The terminal got or lost the focus.
    Focus(bool),
    /// The text (10) or background (11) colour of the terminal.
    Color(u8, [u8; 3]),
    /// The terminal knows the keyboard protocol of kitty.
    Kitty,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mouse {
    pub code: u16,
    /// From zero, unlike in the protocol.
    pub x: u16,
    pub y: u16,
    pub release: bool,
}
impl Mouse {
    pub fn wheel(self) -> Option<i32> {
        match self.code & 0b1100_0011 {
            64 => Some(1),
            65 => Some(-1),
            _ => None,
        }
    }
    /// The left button goes down, without the pointer moving.
    pub fn click(self) -> bool {
        self.code & 0b1110_0011 == 0 && !self.release
    }
}

const PASTE_END: &[u8] = b"\x1b[201~";

pub struct Scanner {
    /// The control character of the prefix key.
    prefix: u8,
    held: Vec<u8>,
    paste: Option<Vec<u8>>,
}
/// What starts at the beginning of the buffer.
enum Token {
    /// So many bytes belong to one key.
    Key(usize),
    Taken(usize, Option<Input>),
    PasteStart(usize),
    Incomplete,
}
impl Scanner {
    pub fn new(prefix: u8) -> Self {
        Self {
            prefix,
            held: vec![],
            paste: None,
        }
    }
    /// Whether the beginning of a sequence waits for the rest.
    pub fn waiting(&self) -> bool {
        !self.held.is_empty() && self.paste.is_none()
    }
    /// The rest did not come, so these are keys.
    pub fn flush(&mut self) -> Option<Input> {
        (self.waiting()).then(|| Input::Keys(std::mem::take(&mut self.held)))
    }
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Input> {
        self.held.extend_from_slice(bytes);
        let all = std::mem::take(&mut self.held);
        let (mut out, mut keys, mut at) = (vec![], vec![], 0);
        while at < all.len() {
            let rest = &all[at..];
            if let Some(text) = &mut self.paste {
                let end = rest.windows(PASTE_END.len()).position(|w| w == PASTE_END);
                if let Some(end) = end {
                    text.extend_from_slice(&rest[..end]);
                    out.extend(self.paste.take().map(Input::Paste));
                    at += end + PASTE_END.len();
                    continue;
                }
                // The end mark may have arrived in part.
                let keep = (1..PASTE_END.len())
                    .rev()
                    .find(|n| rest.ends_with(&PASTE_END[..*n]))
                    .unwrap_or(0);
                text.extend_from_slice(&rest[..rest.len() - keep]);
                self.held = rest[rest.len() - keep..].to_vec();
                break;
            }
            if at > 0 && rest == [0x1b] {
                // The escape key comes alone, so this is a sequence in two parts.
                self.held = rest.to_vec();
                break;
            }
            match token(rest, self.prefix) {
                Token::Key(n) => {
                    keys.extend_from_slice(&rest[..n]);
                    at += n;
                    continue;
                }
                Token::Incomplete => {
                    self.held = rest.to_vec();
                    break;
                }
                Token::PasteStart(n) => {
                    self.paste = Some(vec![]);
                    at += n;
                }
                Token::Taken(n, input) => {
                    at += n;
                    if !keys.is_empty() {
                        out.push(Input::Keys(std::mem::take(&mut keys)));
                    }
                    out.extend(input);
                    continue;
                }
            }
            if !keys.is_empty() {
                out.push(Input::Keys(std::mem::take(&mut keys)));
            }
        }
        if !keys.is_empty() {
            out.push(Input::Keys(keys));
        }
        out
    }
}
/// Parameters and final byte of a control sequence, and its length.
fn csi(rest: &[u8]) -> Option<(&[u8], u8, usize)> {
    let end = rest[2..].iter().position(|b| (0x40..=0x7e).contains(b))? + 2;
    Some((&rest[2..end], rest[end], end + 1))
}
fn token(rest: &[u8], prefix: u8) -> Token {
    if rest[0] == prefix {
        return Token::Taken(1, Some(Input::Prefix));
    }
    if rest[0] != 0x1b {
        return Token::Key(1);
    }
    match rest.get(1) {
        // The escape key itself, which must not wait.
        None => Token::Key(1),
        Some(b'[') => {
            let Some((parameters, last, n)) = csi(rest) else {
                // No sequence of a terminal is that long.
                return if rest.len() > 64 {
                    Token::Key(rest.len())
                } else {
                    Token::Incomplete
                };
            };
            let text = std::str::from_utf8(parameters).unwrap_or_default();
            match (last, text) {
                (b'~', "200") => Token::PasteStart(n),
                (b'I' | b'O', "") => Token::Taken(n, Some(Input::Focus(last == b'I'))),
                (b'M' | b'm', _) if text.starts_with('<') => {
                    Token::Taken(n, mouse(&text[1..], last == b'm').map(Input::Mouse))
                }
                (b'u', _) if text.starts_with('?') => Token::Taken(n, Some(Input::Kitty)),
                (_, _) if text.starts_with(['?', '>', '=']) => Token::Taken(n, None),
                _ => match extended(text, last) {
                    Some((key, control, release))
                        if control && key & 0x1f == prefix as u32 && key >= 0x40 =>
                    {
                        Token::Taken(n, (!release).then_some(Input::Prefix))
                    }
                    _ => Token::Key(n),
                },
            }
        }
        Some(b'O') => match rest.len() {
            2 => Token::Incomplete,
            _ => Token::Key(3),
        },
        Some(b']' | b'P' | b'_') => {
            let bell = rest.iter().position(|b| *b == 7).map(|n| (n, n + 1));
            let string = rest.windows(2).skip(2).position(|w| w == b"\x1b\\");
            let string = string.map(|n| (n + 2, n + 4));
            let Some((end, n)) = bell.into_iter().chain(string).min() else {
                return if rest.len() > 4096 {
                    Token::Taken(rest.len(), None)
                } else {
                    Token::Incomplete
                };
            };
            Token::Taken(n, color(&rest[2..end]))
        }
        // Two keys, because nobody presses this one with Alt.
        Some(b) if *b == prefix => Token::Key(1),
        // Another key together with Alt.
        Some(_) => Token::Key(2),
    }
}
/// Key, whether Control is held, and whether the key goes up, from the encodings that
/// report more than a control character.
fn extended(text: &str, last: u8) -> Option<(u32, bool, bool)> {
    let mut parts = text.split(';');
    let (key, modifiers) = if last == b'u' {
        (
            parts.next()?.split(':').next()?,
            parts.next().unwrap_or("1"),
        )
    } else {
        // modifyOtherKeys
        let modifiers = parts
            .next()
            .filter(|p| last == b'~' && *p == "27")
            .and(parts.next())?;
        (parts.next()?, modifiers)
    };
    let mut modifiers = modifiers.split(':');
    let held = modifiers.next()?.parse::<u32>().ok()?.checked_sub(1)?;
    // Caps and Num Lock do not matter.
    Some((
        key.parse().ok()?,
        held & 0b11_1111 == 4,
        modifiers.next() == Some("3"),
    ))
}
fn mouse(text: &str, release: bool) -> Option<Mouse> {
    let mut n = text.split(';').map(|v| v.parse::<u16>().ok());
    Some(Mouse {
        code: n.next()??,
        x: n.next()??.checked_sub(1)?,
        y: n.next()??.checked_sub(1)?,
        release,
    })
}
/// An answer such as `11;rgb:1e1e/1e1e/2e2e`.
fn color(text: &[u8]) -> Option<Input> {
    let (which, value) = std::str::from_utf8(text).ok()?.split_once(';')?;
    let mut parts = value.strip_prefix("rgb:")?.split('/').map(|p| {
        let n = u32::from_str_radix(p, 16).ok()?;
        let most = (1u32 << (4 * p.len().min(4))) - 1;
        Some((n * 255 / most) as u8)
    });
    let rgb = [parts.next()??, parts.next()??, parts.next()??];
    let which = which.parse().ok().filter(|n| matches!(n, 10 | 11))?;
    Some(Input::Color(which, rgb))
}

/// A key for the workspace itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Ctrl(char),
    Enter,
    Esc,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
}
/// Reads the first key, in all encodings that a terminal may use, and its length.
pub fn key(bytes: &[u8]) -> (Option<Key>, usize) {
    let Some(first) = bytes.first() else {
        return (None, 0);
    };
    let one = |key| (Some(key), 1);
    match (first, bytes.get(1)) {
        (0x1b, Some(b'[')) => match csi(bytes) {
            Some((parameters, last, n)) => {
                let text = std::str::from_utf8(parameters).unwrap_or_default();
                (named(text, last), n)
            }
            None => (None, bytes.len()),
        },
        (0x1b, Some(b'O')) if bytes.len() > 2 => (named("", bytes[2]), 3),
        (0x1b, None) => one(Key::Esc),
        // Alt has no meaning here.
        (0x1b, Some(_)) => (None, 2),
        (b'\r' | b'\n', _) => one(Key::Enter),
        (b'\t', _) => one(Key::Tab),
        (0x7f | 0x08, _) => one(Key::Backspace),
        (c @ 0..=0x1f, _) => one(Key::Ctrl((c | 0x60) as char)),
        (c, _) => {
            let n = match c {
                0xf0.. => 4,
                0xe0.. => 3,
                0xc0.. => 2,
                _ => 1,
            }
            .min(bytes.len());
            let text = std::str::from_utf8(&bytes[..n]).unwrap_or_default();
            (text.chars().next().map(Key::Char), n)
        }
    }
}
fn named(text: &str, last: u8) -> Option<Key> {
    if last == b'u' || text.starts_with("27;") {
        let (key, control, release) = extended(text, last)?;
        let key = match key {
            _ if release => return None,
            13 => Key::Enter,
            27 => Key::Esc,
            9 if text.split(';').nth(1).is_some_and(|m| m.starts_with('2')) => Key::BackTab,
            9 => Key::Tab,
            127 | 8 => Key::Backspace,
            c => {
                let c = char::from_u32(c).filter(|c| !('\u{e000}'..='\u{f8ff}').contains(c))?;
                if control { Key::Ctrl(c) } else { Key::Char(c) }
            }
        };
        return Some(key);
    }
    // The third field of kitty says that the key goes up.
    if text.split(';').nth(1).is_some_and(|m| m.ends_with(":3")) {
        return None;
    }
    Some(match (last, text.split(';').next().unwrap_or_default()) {
        (b'A', _) => Key::Up,
        (b'B', _) => Key::Down,
        (b'C', _) => Key::Right,
        (b'D', _) => Key::Left,
        (b'H', _) | (b'~', "1" | "7") => Key::Home,
        (b'F', _) | (b'~', "4" | "8") => Key::End,
        (b'Z', _) => Key::BackTab,
        (b'M', "") => Key::Enter,
        (b'~', "3") => Key::Delete,
        (b'~', "5") => Key::PageUp,
        (b'~', "6") => Key::PageDown,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn all(text: &str) -> Vec<Input> {
        Scanner::new(0x1c).feed(text.as_bytes())
    }
    fn plain(text: &str) -> Input {
        Input::Keys(text.into())
    }
    #[test]
    fn keys_pass_unchanged() {
        for text in [
            "hello é漢",
            "\x1b",
            "\x1b[A\x1b[1;5C\x1bOP",
            "\x1bb\x03\x04\x07",
            "\x1b[97;5u",
        ] {
            assert_eq!(all(text), [plain(text)], "{text:?}");
        }
    }
    #[test]
    fn the_prefix_in_every_encoding() {
        for text in [
            "\x1c",
            "\x1b[92;5u",
            "\x1b[92;5:1u",
            "\x1b[27;5;92~",
            "\x1b[92:124;69u",
        ] {
            assert_eq!(all(text), [Input::Prefix], "{text:?}");
        }
        assert_eq!(all("a\x1cb"), [plain("a"), Input::Prefix, plain("b")]);
        assert_eq!(all("\x1b\x1c"), [plain("\x1b"), Input::Prefix]);
        // Letting go of it is not another key, and other keys are not the prefix.
        assert_eq!(all("\x1b[92;5:3u"), []);
        for text in ["\\", "\x1b[92;1u", "\x1b[92;7u", "\x1b[28;5u"] {
            assert_eq!(all(text), [plain(text)], "{text:?}");
        }
        assert_eq!(
            Scanner::new(0).feed(b"\x1b[64;5u\0"),
            [Input::Prefix, Input::Prefix]
        );
    }
    #[test]
    fn pasted_text_is_never_a_command() {
        let text = "one\x1c\ntwo\x1b[92;5u";
        let whole = format!("a\x1b[200~{text}\x1b[201~b");
        let expected = [plain("a"), Input::Paste(text.into()), plain("b")];
        assert_eq!(all(&whole), expected);
        // In any parts.
        for cut in 1..whole.len() {
            let mut s = Scanner::new(0x1c);
            let mut got = s.feed(&whole.as_bytes()[..cut]);
            got.extend(s.feed(&whole.as_bytes()[cut..]));
            let paste: Vec<_> = got
                .iter()
                .filter(|i| matches!(i, Input::Paste(_)))
                .collect();
            assert_eq!(paste, [&expected[1]], "{cut}");
            assert!(!got.contains(&Input::Prefix), "{cut}");
        }
    }
    #[test]
    fn mouse_focus_and_answers() {
        let click = Mouse {
            code: 0,
            x: 4,
            y: 6,
            release: false,
        };
        assert_eq!(all("\x1b[<0;5;7M"), [Input::Mouse(click)]);
        assert!(click.click() && click.wheel().is_none());
        assert_eq!(all("\x1b[<64;1;1M\x1b[I\x1b[O").len(), 3);
        assert_eq!(
            all("\x1b]11;rgb:ffff/8080/0000\x1b\\\x1b]10;rgb:ff/80/00\x07\x1b[?1u\x1b[?62;22c"),
            [
                Input::Color(11, [255, 128, 0]),
                Input::Color(10, [255, 128, 0]),
                Input::Kitty
            ]
        );
    }
    #[test]
    fn half_a_sequence_waits() {
        let mut s = Scanner::new(0x1c);
        assert_eq!(s.feed(b"\x1b[1;"), []);
        assert!(s.waiting());
        assert_eq!(s.feed(b"5C"), [plain("\x1b[1;5C")]);
        assert_eq!(s.feed(b"\x1b["), []);
        assert_eq!(s.flush(), Some(plain("\x1b[")));
        assert!(!s.waiting());
    }
    fn keys(mut bytes: &[u8]) -> Vec<Key> {
        let mut out = vec![];
        while !bytes.is_empty() {
            let (key, n) = key(bytes);
            out.extend(key);
            bytes = &bytes[n..];
        }
        out
    }
    #[test]
    fn keys_of_the_menu() {
        assert_eq!(
            keys("/é\r\x7f\x1b[A\x1bOB\x1b[5~\x15".as_bytes()),
            [
                Key::Char('/'),
                Key::Char('é'),
                Key::Enter,
                Key::Backspace,
                Key::Up,
                Key::Down,
                Key::PageUp,
                Key::Ctrl('u')
            ]
        );
        assert_eq!(keys(b"\x1b"), [Key::Esc]);
        assert_eq!(
            keys(b"\x1b[13u\x1b[27u\x1b[97;5u\x1b[97;1:3u"),
            [Key::Enter, Key::Esc, Key::Ctrl('a')]
        );
    }
}
