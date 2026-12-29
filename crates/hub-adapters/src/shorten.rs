//! Turns a JSON record of any size into a small one with the same structure, without
//! ever holding the original. Long texts keep their beginning and long lists their
//! first elements, so that sessions, timestamps and usage survive.
use anyhow::{Result, bail, ensure};
use std::io::BufRead;

/// Bytes kept of one text.
const TEXT: usize = 8 << 10;
/// Bytes kept of one text once the result has grown to [`LARGE`].
const SHORT_TEXT: usize = 512;
const LARGE: usize = 256 << 10;
/// Text read beyond the part that is kept, so that a secret at the cut is seen whole
/// before it is masked.
const CONTEXT: usize = 2 << 10;
/// Elements kept of one list, and members of one object.
const ELEMENTS: usize = 256;
const MEMBERS: usize = 1024;
/// Beyond [`LARGE`], values this deep are left out.
const DEEP: usize = 5;
/// Records that are still larger are rejected.
const LIMIT: usize = 2 << 20;
/// Nesting that `serde_json` accepts, too.
const NESTING: usize = 100;

/// A record as it was found at the reader.
pub struct Line {
    /// Bytes of the original, with the newline.
    pub size: usize,
    /// The shortened record, or nothing if it is not valid or too complex.
    pub text: Option<String>,
}
/// Reads one line. Returns nothing when its end was not written yet.
pub fn line(reader: &mut dyn BufRead) -> Result<Option<Line>> {
    let mut scan = Scan::new(reader, true);
    let text = scan.record();
    if let Some(error) = scan.failure.take() {
        return Err(error.into());
    }
    // An invalid record must not hide the next one.
    while !scan.ended && scan.next().is_some() {}
    if let Some(error) = scan.failure.take() {
        return Err(error.into());
    }
    Ok(scan.ended.then_some(Line {
        size: scan.size,
        text: text.ok(),
    }))
}
/// Reads one document up to the end of the file.
pub fn document(reader: &mut dyn BufRead) -> Result<String> {
    Scan::new(reader, false).record()
}

struct Scan<'a> {
    reader: &'a mut dyn BufRead,
    /// Whether a newline ends the record.
    line: bool,
    size: usize,
    ended: bool,
    peeked: Option<u8>,
    failure: Option<std::io::Error>,
    out: Vec<u8>,
}
impl<'a> Scan<'a> {
    fn new(reader: &'a mut dyn BufRead, line: bool) -> Self {
        Self {
            reader,
            line,
            size: 0,
            ended: false,
            peeked: None,
            failure: None,
            out: vec![],
        }
    }
    fn next(&mut self) -> Option<u8> {
        if let Some(byte) = self.peeked.take() {
            return Some(byte);
        }
        if self.ended {
            return None;
        }
        let byte = loop {
            match self.reader.fill_buf() {
                Ok(buffer) => break *buffer.first()?,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.failure = Some(e);
                    return None;
                }
            }
        };
        self.reader.consume(1);
        self.size += 1;
        if self.line && byte == b'\n' {
            self.ended = true;
            return None;
        }
        Some(byte)
    }
    /// The next byte that is not white space.
    fn token(&mut self) -> Result<u8> {
        loop {
            match self.next() {
                Some(b' ' | b'\t' | b'\r' | b'\n') => {}
                Some(byte) => return Ok(byte),
                None => bail!("incomplete record"),
            }
        }
    }
    fn record(&mut self) -> Result<String> {
        self.value(0, true)?;
        ensure!(self.token().is_err(), "trailing data");
        let text = String::from_utf8(std::mem::take(&mut self.out))?;
        // Numbers and literals were copied without a check.
        serde_json::from_str::<serde::de::IgnoredAny>(&text)?;
        Ok(text)
    }
    /// Copies a value to the output, or skips it.
    fn value(&mut self, depth: usize, keep: bool) -> Result<()> {
        ensure!(
            depth <= NESTING && self.out.len() <= LIMIT,
            "record too complex"
        );
        match self.token()? {
            b'"' => {
                let limit = if self.out.len() < LARGE {
                    TEXT
                } else {
                    SHORT_TEXT
                };
                let text = self.text(if keep { limit } else { 0 })?;
                if keep {
                    self.out.extend(text);
                }
            }
            b'{' => self.children(b'}', depth, keep)?,
            b'[' => self.children(b']', depth, keep)?,
            first => {
                // A number or a literal. `serde_json` checks it later.
                let mut scalar = vec![first];
                while let Some(byte) = self.next() {
                    if matches!(byte, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                        self.peeked = Some(byte);
                        break;
                    }
                    ensure!(scalar.len() < 512, "invalid value");
                    scalar.push(byte);
                }
                if keep {
                    self.out.extend(scalar);
                }
            }
        }
        Ok(())
    }
    fn children(&mut self, end: u8, depth: usize, keep: bool) -> Result<()> {
        let object = end == b'}';
        if keep {
            self.out.push(if object { b'{' } else { b'[' });
        }
        let limit = if object { MEMBERS } else { ELEMENTS };
        let mut kept = 0;
        let mut first = true;
        loop {
            let token = self.token()?;
            if token == end && first {
                break;
            }
            self.peeked = Some(token);
            first = false;
            let keep = keep && kept < limit && (self.out.len() < LARGE || depth + 1 < DEEP);
            let start = self.out.len();
            if keep && kept > 0 {
                self.out.push(b',');
            }
            if object {
                ensure!(self.token()? == b'"', "invalid key");
                let name = self.text(if keep { SHORT_TEXT } else { 0 })?;
                ensure!(self.token()? == b':', "invalid member");
                if keep {
                    self.out.extend(name);
                    self.out.push(b':');
                }
            }
            self.value(depth + 1, keep)?;
            if keep {
                debug_assert!(self.out.len() > start);
                kept += 1;
            }
            match self.token()? {
                b',' => {}
                byte if byte == end => break,
                _ => bail!("invalid separator"),
            }
        }
        if keep {
            self.out.push(end);
        }
        Ok(())
    }
    /// Reads a text after its opening quote and returns it as JSON.
    fn text(&mut self, limit: usize) -> Result<Vec<u8>> {
        let mut raw = vec![b'"'];
        let mut skipped = 0usize;
        // End of the last complete word.
        let mut word = 1;
        loop {
            let Some(byte) = self.next() else {
                bail!("incomplete text")
            };
            if byte == b'"' {
                break;
            }
            let escaped = if byte == b'\\' {
                let Some(escaped) = self.next() else {
                    bail!("incomplete text")
                };
                Some(escaped)
            } else {
                None
            };
            if skipped > 0 || raw.len() > limit + CONTEXT {
                skipped += 1 + usize::from(escaped.is_some());
                continue;
            }
            raw.push(byte);
            raw.extend(escaped);
            if byte == b' ' || matches!(escaped, Some(b'n' | b't' | b'r')) {
                word = raw.len();
            }
        }
        if raw.len() <= limit && skipped == 0 {
            raw.push(b'"');
            return Ok(raw);
        }
        if limit == 0 {
            return Ok(raw);
        }
        // A word that may go on is dropped, because half a secret looks harmless.
        let total = raw.len() - 1 + skipped;
        if skipped > 0 {
            raw.truncate(word);
        }
        raw.push(b'"');
        let mut text: String = serde_json::from_slice(&raw)?;
        // Terminals wrap long words, so the one before a line break may belong to
        // the word that was dropped.
        let least = text.len().saturating_sub(CONTEXT);
        while skipped > 0 && text.len() > least {
            let words = text.trim_end().len();
            if !text[words..].contains(['\n', '\r']) {
                break;
            }
            let word = text[..words].rfind(char::is_whitespace);
            text.truncate(word.map_or(0, |i| i + 1));
        }
        // Mask first, then cut at a word again.
        let safe = hub_redact::clean(&text);
        let mut end = safe.floor_char_boundary(limit);
        if end < safe.len() {
            end = safe[..end].rfind(char::is_whitespace).unwrap_or(0);
        }
        let kept = &safe[..end];
        Ok(serde_json::to_vec(&format!(
            "{kept} [truncated, {total} bytes in total]"
        ))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn short(text: &str) -> Result<Value> {
        let text = format!("{text}\nnext");
        let mut reader = text.as_bytes();
        let line = line(&mut reader)?.unwrap();
        assert_eq!(line.size, text.len() - 4);
        assert_eq!(reader, b"next");
        Ok(serde_json::from_str(&line.text.unwrap())?)
    }
    #[test]
    fn small_records_are_unchanged() -> Result<()> {
        for text in [
            r#"{"a":[1,-2.5e3,true,null,"\u00e9\n\"x\\"],"b":{},"c":[],"d":{"e":"é"}}"#,
            r#" [ { "a" : [ ] } , 1 ] "#,
            r#""only text""#,
        ] {
            assert_eq!(short(text)?, serde_json::from_str::<Value>(text)?);
        }
        Ok(())
    }
    #[test]
    fn usage_after_large_content_survives() -> Result<()> {
        let blocks: Vec<_> = (0..400)
            .map(|i| json!({"type":"text","text":format!("block {i} ").repeat(3000)}))
            .collect();
        let record = json!({"sessionId":"s","message":{"id":"m","content":blocks,
            "usage":{"input_tokens":7,"cache":{"read":3}}},"timestamp":"now"});
        // Members in this order, as vendors write them.
        let text = format!(
            r#"{{"sessionId":"s","message":{{"id":"m","content":{},"usage":{{"input_tokens":7,"cache":{{"read":3}}}}}},"timestamp":"now"}}"#,
            record["message"]["content"]
        );
        assert!(text.len() > 10 << 20);
        let v = short(&text)?;
        assert!(v.to_string().len() < 1 << 20);
        assert_eq!(v["message"]["usage"], record["message"]["usage"]);
        assert_eq!(
            (&v["sessionId"], &v["timestamp"]),
            (&json!("s"), &json!("now"))
        );
        assert_eq!(v["message"]["id"], "m");
        let first = v["message"]["content"][0]["text"].as_str().unwrap();
        assert!(first.starts_with("block 0 ") && first.contains("[truncated, "));
        Ok(())
    }
    #[test]
    fn no_part_of_a_secret_survives_a_cut() -> Result<()> {
        // One token, one that a terminal wrapped, one after a header name, and a key.
        let secret = "sk-ant-api03-Zk9vQ2xN7bR4tY8uW1eP5sD3";
        let wrapped = "aB3dE5fG7hJ9kL2mN4pQ\n  R6sT8uV1wX3yZ5aB7cD9";
        let header = "Authorization: Bearer abcdefghijklmnop";
        let key = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\nBKcwggSjAgEAAoIBAQC7\n-----END PRIVATE KEY-----";
        for secret in [secret, wrapped, header, key] {
            for before in (TEXT - secret.len() - 3)..(TEXT + 4) {
                let filler = "word ".repeat(before / 5) + &" ".repeat(before % 5);
                for after in [" end".repeat(2000), "x".repeat(9000)] {
                    let text = format!("{filler}{secret}{after}");
                    let v = short(&json!({ "text": text }).to_string())?;
                    let kept = v["text"].as_str().unwrap();
                    let scrubbed = hub_redact::clean(&v.to_string());
                    for part in secret.split_whitespace().filter(|p| p.len() > 12) {
                        for piece in part.as_bytes().windows(8) {
                            let piece = std::str::from_utf8(piece)?;
                            assert!(
                                !scrubbed.contains(piece)
                                    || "Authorization: PRIVATE KEY-----BEGIN END".contains(piece),
                                "{piece:?} of {secret:?} at {before}: {:?}",
                                &kept[kept.floor_char_boundary(kept.len().saturating_sub(120))..]
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
    #[test]
    fn invalid_and_unfinished_records_do_not_hide_the_next() -> Result<()> {
        for text in [
            "xxxxxxx",
            r#"{"a":"#,
            r#"{"a" 1}"#,
            r#"["open"#,
            r#"[1,2"#,
            r#"{"a":1}}"#,
            &"[".repeat(5000),
        ] {
            let input = format!("{text}\n{{}}\n");
            let mut reader = input.as_bytes();
            let found = line(&mut reader)?.unwrap();
            assert!(found.text.is_none(), "{text}");
            assert_eq!(found.size, text.len() + 1);
            assert_eq!(line(&mut reader)?.unwrap().text.unwrap(), "{}");
        }
        assert!(line(&mut r#"{"a":1}"#.as_bytes())?.is_none());
        assert!(document(&mut "{\n\"a\": 1\n}".as_bytes())? == r#"{"a":1}"#);
        Ok(())
    }
    #[test]
    fn huge_numbers_of_values_stay_small() -> Result<()> {
        let list = format!("{{\"v\":[{}1],\"last\":2}}", "0.25,".repeat(1_000_000));
        let v = short(&list)?;
        assert_eq!(v["v"].as_array().unwrap().len(), ELEMENTS);
        assert_eq!(v["last"], 2);
        let nested = format!(
            "[{}0]",
            format!("[{}0],", "[1,[2,[3]]],".repeat(300)).repeat(300)
        );
        assert!(short(&nested)?.to_string().len() < LIMIT);
        Ok(())
    }
}
