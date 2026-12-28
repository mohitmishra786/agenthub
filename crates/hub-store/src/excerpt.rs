//! Keep original spellings for exact matches. Bound both output and scratch
//! even for multi-megabyte tool results. Never change the archived bytes.
use std::collections::HashSet;

const LITERAL: usize = 1536;
const EXPANDED: usize = 512;

fn opaque(word: &str) -> bool {
    let bytes = word.as_bytes();
    if bytes.len() > 384 {
        return true;
    }
    if bytes.len() < 24 {
        return false;
    }
    if bytes.iter().all(u8::is_ascii_hexdigit) {
        return true;
    }
    if bytes.len() >= 48
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=_-".contains(b))
        && (word.ends_with('=') || !word.contains(['_', '-', '/']) || word.contains('+'))
    {
        return true;
    }
    (1..=8).any(|n| bytes[n..].iter().zip(bytes).all(|(a, b)| a == b))
}

fn add(out: &mut String, word: &str, cap: usize) -> bool {
    if out.len() + word.len() + usize::from(!out.is_empty()) > cap {
        return false;
    }
    if !out.is_empty() {
        out.push(' ')
    }
    out.push_str(word);
    true
}

pub fn project(text: &str) -> (String, String) {
    // Collect plain words separately so repeated boilerplate cannot consume
    // the space reserved for symbols occurring later in a transcript.
    let mut buckets: [String; 3] = Default::default();
    let mut seen = HashSet::new();
    for raw in text.split(|c: char| !(c.is_alphanumeric() || "_-./\\+=".contains(c))) {
        let w = raw.trim_matches(['.', '-', '=', '+']);
        if w.is_empty() || opaque(raw) || seen.contains(w) {
            continue;
        }
        let class = if w.contains(['/', '\\'])
            || w.starts_with("ERR_")
            || (w.starts_with('E') && w.len() >= 4 && w[1..].bytes().all(|b| b.is_ascii_digit()))
        {
            0
        } else if w.contains(['_', '.'])
            || w.as_bytes()
                .windows(2)
                .any(|p| p[0].is_ascii_lowercase() && p[1].is_ascii_uppercase())
        {
            1
        } else {
            2
        };
        if add(&mut buckets[class], w, LITERAL) {
            seen.insert(w);
        }
    }
    let mut literal = String::new();
    let mut expanded = String::new();
    let mut terms = HashSet::new();
    for w in buckets.iter().flat_map(|s| s.split_whitespace()) {
        if !add(&mut literal, w, LITERAL) {
            continue;
        }
        for term in super::terms(w).split_whitespace() {
            if !term.eq_ignore_ascii_case(w)
                && !terms.contains(&term.to_lowercase())
                && add(&mut expanded, term, EXPANDED)
            {
                terms.insert(term.to_lowercase());
            }
        }
    }
    (literal, expanded)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filters_noise_and_bounds_multibyte_words() {
        let s = format!(
            "{} {} {} {} src/app/run.rs parseConfig ERR_CONNECTION_REFUSED",
            "QUJD".repeat(6000),
            "deadbeef".repeat(20),
            "aB+".repeat(40),
            (0..3000).map(|i| format!("東京{i} ")).collect::<String>()
        );
        let (body, expanded) = project(&s);
        assert!(body.len() <= LITERAL && expanded.len() <= EXPANDED);
        assert!(
            body.contains("src/app/run.rs")
                && body.contains("parseConfig")
                && body.contains("ERR_CONNECTION_REFUSED")
        );
        for x in ["QUJD", "deadbeef", "aB+"] {
            assert!(!body.contains(x))
        }
        assert_eq!(
            project("parseConfig parse_config parseConfig").1,
            "parse Config"
        );
    }
}
