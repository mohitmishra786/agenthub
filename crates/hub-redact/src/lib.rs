//! Scrub structured values before indexing or returning browser data.
use regex::{Captures, Regex};
use serde_json::Value;
use std::{collections::BTreeMap, sync::LazyLock};

const MASK: &str = "[REDACTED]";
static KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(password|passwd|cookie|authorization|api[._-]?key|credential|secret|token$|private[._-]?key)").unwrap()
});
static RULES: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    [
        ("pem", r"(?s)-----BEGIN [^-]*PRIVATE KEY-----.*?(?:-----END [^-]*PRIVATE KEY-----|\z)"),
        ("header", r"(?i)\b(?:set-cookie|cookie|authorization|x-api-key)\s*[:=][^\r\n]*(?:\r?\n[ \t]+[^\r\n]+)*"),
        ("query", r#"(?i)(?:[?&]|&amp;)(?:token|api[_-]?key|key)=[^\s&#"'<>]+"#),
        ("assignment", r#"(?i)\b[\w.-]*(?:passw(?:or)?d|api[_-]?key|secret|token|credential)[\w.-]*["']?\s*[:=]\s*(?:"[^"]*"|'[^']*'|[^\s,;&]+)"#),
        ("jwt", r"\beyJ[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}"),
        ("credential", r"(?i)\b(?:bearer\s+\S+|(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|AKIA|AIza)[a-z0-9_.-]{6,}|[a-z]+://[^/\s:@]+:[^/\s@]+@)"),
        ("entropy", r"[A-Za-z0-9_+/=-]{24,}"),
    ].map(|(name,pattern)| (name,Regex::new(pattern).unwrap())).into()
});

// Join only candidate token runs for detection. Ordinary line breaks remain byte-for-byte intact.
static WRAPPED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\w./+=?:&-]+(?:[ \t]*\r?\n[ \t│┃]*[\w./+=?&-]+)+").unwrap());
static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)(?:\b(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|AKIA|AIza|eyJ)|(?:api[_-]?key|password|secret|token|[?&]key)=)"
).unwrap()
});
fn looks_random(s: &str) -> bool {
    let bytes = s.as_bytes();
    // Bare object IDs and normal source identifiers are common in build logs.
    if bytes.iter().all(u8::is_ascii_hexdigit)
        || !bytes.iter().any(u8::is_ascii_digit)
            && bytes.iter().all(|b| b.is_ascii_alphabetic() || *b == b'_')
    {
        return false;
    }
    entropy(bytes) >= 4.1
}
#[derive(Default, Debug)]
pub struct Scrubbed {
    bytes: Vec<u8>,
    pub hits: BTreeMap<&'static str, u64>,
}
impl Scrubbed {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes).expect("scrubber emits UTF-8")
    }
    fn text(&mut self, s: &str) -> String {
        let mut out = WRAPPED
            .replace_all(s, |c: &Captures| {
                let joined: String = c[0]
                    .chars()
                    .filter(|ch| !ch.is_whitespace() && !matches!(ch, '│' | '┃'))
                    .collect();
                let before = &s[..c.get(0).unwrap().start()];
                let field = before
                    .rsplit(['\n', '\r'])
                    .next()
                    .unwrap_or_default()
                    .trim_end()
                    .to_ascii_lowercase();
                if PREFIX.is_match(&joined)
                    || (joined.len() >= 24 && looks_random(&joined))
                    || [
                        "bearer",
                        "authorization:",
                        "cookie:",
                        "x-api-key:",
                        "token=",
                        "secret=",
                        "password=",
                        "api_key=",
                    ]
                    .iter()
                    .any(|suffix| field.ends_with(suffix))
                {
                    *self.hits.entry("wrapped").or_default() += 1;
                    // A following header name can look like the final wrapped segment.
                    let end = c.get(0).unwrap().end();
                    if s[end..].starts_with(':') {
                        format!("{MASK}\n{}", c[0].rsplit('\n').next().unwrap_or_default())
                    } else {
                        MASK.to_string()
                    }
                } else {
                    c[0].to_owned()
                }
            })
            .into_owned();
        for (name, r) in RULES.iter() {
            out = r
                .replace_all(&out, |c: &Captures| {
                    if *name == "entropy" && !looks_random(&c[0]) {
                        return c[0].to_string();
                    }
                    *self.hits.entry(name).or_default() += 1;
                    MASK.to_owned()
                })
                .into_owned();
        }
        out
    }
    fn walk(&mut self, v: &mut Value, nesting: u8) {
        match v {
            Value::Object(m) => {
                let sensitive = ["key", "name"].iter().any(|k| {
                    m.get(*k)
                        .and_then(Value::as_str)
                        .is_some_and(|s| KEY.is_match(s))
                });
                for (key, mut val) in std::mem::take(m) {
                    if KEY.is_match(&key) || (sensitive && key == "value") {
                        *self.hits.entry("field").or_default() += 1;
                        val = Value::from(MASK)
                    } else {
                        self.walk(&mut val, nesting)
                    }
                    m.insert(self.text(&key), val);
                }
            }
            Value::Array(a) => {
                for child in a {
                    self.walk(child, nesting)
                }
            }
            Value::String(s) => {
                if s.trim_start().starts_with(['{', '[', '"'])
                    && let Ok(mut nested) = serde_json::from_str::<Value>(s)
                {
                    if nesting >= 4 {
                        *self.hits.entry("nesting").or_default() += 1;
                        *s = MASK.into();
                    } else {
                        let before = self.hits.values().sum::<u64>();
                        self.walk(&mut nested, nesting + 1);
                        if self.hits.values().sum::<u64>() > before {
                            *s = nested.to_string();
                        }
                    }
                } else {
                    *s = self.text(s)
                }
            }
            _ => {}
        }
    }
}
fn entropy(bytes: &[u8]) -> f64 {
    let mut count = [0usize; 256];
    for b in bytes {
        count[*b as usize] += 1
    }
    count
        .into_iter()
        .filter(|&n| n != 0)
        .map(|n| {
            let p = n as f64 / bytes.len() as f64;
            -p * p.log2()
        })
        .sum()
}
pub fn scrub(raw: &str) -> Scrubbed {
    let mut result = Scrubbed::default();
    result.bytes = if let Ok(mut value) = serde_json::from_str::<Value>(raw) {
        result.walk(&mut value, 0);
        if result.hits.is_empty() {
            raw.as_bytes().to_vec()
        } else {
            serde_json::to_vec(&value).unwrap()
        }
    } else {
        result.text(raw).into_bytes()
    };
    result
}
pub fn clean(raw: &str) -> String {
    scrub(raw).as_str().to_owned()
}
/// Keep sessions distinct when a random-looking vendor ID would be masked.
pub fn identity(raw: &str) -> String {
    let safe = clean(raw);
    if safe == raw {
        return safe;
    }
    format!("id-{}", &blake3::hash(raw.as_bytes()).to_hex()[..16])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn masked_identities_stay_distinct() {
        let uuid = "019b2f4e-7c1d-7e53-a1b2-0c4d5e6f7a8b";
        assert_eq!(identity(uuid), uuid);
        let raw = [
            "ses_4kQz8XvB2mNc7RtYw1LpHd9s",
            "ses_9aWe3RtY6uIo0PsDf5GhJk2L",
        ];
        assert!(raw.iter().all(|id| clean(id) == MASK));
        assert_ne!(identity(raw[0]), identity(raw[1]));
        assert!(raw.iter().all(|id| !identity(id).contains(&id[4..])));
    }
    #[test]
    fn structured_and_text() {
        for raw in [
            r#"{"api_key":"hide","attributes":[{"key":"http.request.header.cookie","value":{"stringValue":"hide"}}]}"#,
            "Cookie: sid=hide; x=hide",
            "OPENAI_API_KEY=hide",
            "password: hide",
            "Authorization: Bearer hide",
            "-----BEGIN PRIVATE KEY-----\nhide\n-----END PRIVATE KEY-----",
        ] {
            let safe = scrub(raw);
            assert!(!safe.as_str().contains("hide"));
            assert!(!safe.hits.is_empty());
        }
    }
    #[test]
    fn entropy_and_preservation() {
        assert_eq!(clean("aB2cD3eF4gH5iJ6kL7mN8oP9"), MASK);
        assert_eq!(clean("{ \"hello\": 42 }"), "{ \"hello\": 42 }");
    }
}

#[cfg(test)]
mod adversarial {
    use super::*;
    use serde_json::json;
    #[test]
    fn gemini_terminal_wrap() {
        for secret in [
            "sk-proj-topunseen\n  │ lastpart",
            "sk-\r\n  topunseen\n  lastpart",
            "ghp_topunseen\nlastpart",
            "GEMINI_API_KEY=topunseen\n  lastpart",
            "Authorization: Bearer topunseen\nlastpart",
            "Cookie: sid=topunseen\nlastpart",
        ] {
            let result = clean(secret);
            assert!(
                !result.contains("topunseen") && !result.contains("lastpart"),
                "{result}"
            );
        }
    }
    #[test]
    fn wrapped_random_token() {
        assert_eq!(clean("aB2cD3eF4gH5\n  iJ6kL7mN8oP9"), MASK);
    }
    #[test]
    fn nested_embedded_json() {
        let inner = json!({"password":"invisible","label":"safe"});
        let raw = json!({"body":json!({"args":inner.to_string()}).to_string()});
        let out = clean(&raw.to_string());
        assert!(out.contains("safe") && !out.contains("invisible"));
        let outer: Value = serde_json::from_str(&out).unwrap();
        let middle: Value = serde_json::from_str(outer["body"].as_str().unwrap()).unwrap();
        let parsed: Value = serde_json::from_str(middle["args"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["password"], MASK);
    }
    #[test]
    fn too_deep_fails_closed() {
        let mut raw = json!({"secret":"invisible"});
        for _ in 0..7 {
            raw = json!({"wrapped":raw.to_string()});
        }
        assert!(!clean(&raw.to_string()).contains("invisible"));
    }
    #[test]
    fn headers_and_cookies() {
        let raw = "Authorization: Bearer hide1\r\nCookie: sid=hide2; other=hide3\r\nSet-Cookie: session=hide4; Secure\r\nX-Api-Key: hide5";
        assert!(!clean(raw).contains("hide"));
    }
    #[test]
    fn sensitive_query_params() {
        let out =
            clean("https://example.org/?key=hidden1&token=hidden2&api_key=hidden3&debug=true");
        assert!(out.contains("debug=true") && !out.contains("hidden"));
    }
    #[test]
    fn jwt_segments_are_removed_together() {
        let out = clean("text eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.hiddenpart next");
        assert_eq!(out, "text [REDACTED] next");
    }
    #[test]
    fn pem_fails_closed_at_eof() {
        assert_eq!(
            clean("prefix -----BEGIN RSA PRIVATE KEY-----\nprivate\nmaterial"),
            "prefix [REDACTED]"
        );
    }
    #[test]
    fn preserve_normal_code_and_hashes() {
        for text in [
            "let account_configuration_builder = AccountConfigurationBuilder::new();",
            "const validateApplicationResponse = (request: Request) => request.url;",
            "0123456789abcdef0123456789abcdef01234567",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "src/foo/bar.rs ERR_CONNECTION_REFUSED E0425",
            "fn main() {\n  println!(\"hello\");\n}",
        ] {
            assert_eq!(clean(text), text);
        }
    }
}
