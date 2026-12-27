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
("pem",r"(?s)-----BEGIN [^-]*PRIVATE KEY-----.*?(?:-----END [^-]*PRIVATE KEY-----|\z)"),
("header",r"(?im)\b(?:set-cookie|cookie|authorization)\s*[:=][^\r\n]*"),
("assignment",r#"(?i)\b[\w.-]*(?:passw(?:or)?d|api[_-]?key|secret|token|credential)[\w.-]*["']?\s*[:=]\s*(?:"[^"]*"|'[^']*'|[^\s,;&]+)"#),
("credential",r"(?i)\b(?:bearer\s+\S+|(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|AKIA|AIza)[a-z0-9_.-]{6,}|[a-z]+://[^/\s:@]+:[^/\s@]+@)"),
("entropy",r"[A-Za-z0-9_+/=-]{24,}")
].map(|(n,r)|(n,Regex::new(r).unwrap())).into()
});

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
        let mut out = s.to_owned();
        for (name, r) in RULES.iter() {
            out = r
                .replace_all(&out, |c: &Captures| {
                    if *name == "entropy" && entropy(c[0].as_bytes()) < 4.1 {
                        return c[0].to_string();
                    }
                    *self.hits.entry(name).or_default() += 1;
                    MASK.to_owned()
                })
                .into_owned();
        }
        out
    }
    fn walk(&mut self, v: &mut Value) {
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
                        self.walk(&mut val)
                    }
                    m.insert(self.text(&key), val);
                }
            }
            Value::Array(a) => {
                for child in a {
                    self.walk(child)
                }
            }
            Value::String(s) => *s = self.text(s),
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
        result.walk(&mut value);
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

#[cfg(test)]
mod tests {
    use super::*;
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
