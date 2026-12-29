//! Bound interactive output; retain scrubbed full DOM by hash.
use crate::moli::Cdp;
use anyhow::{Context, Result, ensure};
use hub_redact::{clean, scrub};
use hub_schema::Config;
use hub_store::Store;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::time::sleep;

/// Time to keep the page of an inspection.
const SNAPSHOT_SECS: u64 = 7 * 86_400;

async fn refs(cdp: &mut Cdp, refresh: bool) -> Result<Vec<String>> {
    let v = cdp
        .eval(if refresh {
            include_str!("inspect.js")
        } else {
            "window.__hubLabels"
        })
        .await?;
    let mut lines = vec![];
    let mut bytes = 0;
    for item in v.as_array().context("expected interactive nodes")? {
        let text = clean(&cdp.conceal(item.as_str().context("invalid node")?));
        bytes += text.len() + 1;
        if bytes > 3000 {
            break;
        }
        lines.push(text)
    }
    Ok(lines)
}
pub async fn inspect(cdp: &mut Cdp, cfg: &Config) -> Result<Value> {
    let lines = refs(cdp, true).await?;
    let dom = cdp.eval(include_str!("spill.js")).await?;
    let body = scrub(&cdp.conceal(dom.as_str().context("missing DOM")?));
    let store = Store::open(&cfg.home)?;
    let id = store.put(&body)?;
    // Nothing else refers to it, so this lets `gc` delete it later.
    store.cache(&format!("snapshot:{id}"), &body, SNAPSHOT_SECS)?;
    Ok(json!({"refs":lines,"blob":id}))
}
/// Lines of visible text, with live regions named.
async fn texts(cdp: &mut Cdp) -> Result<Vec<String>> {
    let v = cdp.eval(include_str!("text.js")).await?;
    let lines = v.as_array().context("expected text")?;
    Ok(lines
        .iter()
        .filter_map(|l| Some(clean(&cdp.conceal(l.as_str()?))))
        .collect())
}
/// Lines of `a` that are not in `b`, where equal lines count one by one.
fn missing<'a>(a: &'a [String], b: &[String]) -> Vec<&'a str> {
    let mut left = HashMap::<&str, usize>::new();
    for line in b {
        *left.entry(line).or_default() += 1;
    }
    a.iter()
        .map(String::as_str)
        .filter(|line| match left.get_mut(line) {
            Some(n @ 1..) => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .collect()
}
/// Live regions first, because they say what happened, and at most `limit` bytes.
fn brief(mut lines: Vec<&str>, limit: usize) -> Vec<String> {
    let live = ["alert: ", "status: ", "live: ", "progressbar: ", "log: "];
    lines.sort_by_key(|l| !live.iter().any(|p| l.starts_with(p)));
    let (mut out, mut size) = (vec![], 0);
    for (i, line) in lines.iter().enumerate() {
        size += line.len() + 1;
        if size > limit {
            out.push(format!("and {} more lines", lines.len() - i));
            break;
        }
        out.push((*line).to_owned());
    }
    out
}
impl Cdp {
    /// Removes typed secrets, also one that the limit of a line cut off.
    pub(crate) fn conceal(&self, text: &str) -> String {
        conceal(text.to_owned(), &self.secrets)
    }
    fn keep_secret(&mut self, value: &str) {
        // Shorter ones would hide pieces of ordinary words.
        if value.len() < 3 {
            return;
        }
        let html = value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        for form in [value.to_owned(), html] {
            if !self.secrets.contains(&form) {
                self.secrets.push(form);
            }
        }
        // The longest first, because one can be a part of another.
        self.secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    }
}
fn conceal(mut line: String, secrets: &[String]) -> String {
    const MASK: &str = "[REDACTED]";
    for secret in secrets {
        line = line.replace(secret.as_str(), MASK);
        let cut = secret
            .char_indices()
            .skip(3)
            .map(|(at, _)| &secret[..at])
            .filter(|start| line.ends_with(start))
            .last();
        if let Some(start) = cut {
            line.truncate(line.len() - start.len());
            line.push_str(MASK);
        }
    }
    line
}
/// How long a page may take to react to an action, and to go on after that.
const REACTION: Duration = Duration::from_millis(400);
const QUIET: Duration = Duration::from_millis(200);
const POLL: Duration = Duration::from_millis(50);

pub async fn act(cdp: &mut Cdp, actions: &[Value]) -> Result<Value> {
    ensure!((1..=20).contains(&actions.len()), "expected 1–20 actions");
    let before = refs(cdp, false)
        .await
        .context("inspect this page first, refs belong to one document")?;
    let text = texts(cdp).await?;
    for a in actions {
        let id = a["ref"]
            .as_str()
            .and_then(|s| s.strip_prefix("@e"))
            .and_then(|s| s.parse::<usize>().ok())
            .context("invalid ref")?;
        ensure!((1..=before.len()).contains(&id), "unknown element");
        let v = cdp
            .eval(&format!("{}({a})", include_str!("action.js")))
            .await?;
        if v.is_object() {
            cdp.call(
                "Input.dispatchMouseEvent",
                json!({"type":"mouseMoved","x":v["x"],"y":v["y"]}),
            )
            .await?;
        } else {
            ensure!(
                v == true || v == "secret",
                "blocked, stale or unsupported action"
            )
        }
        if v == "secret" {
            cdp.keep_secret(a["value"].as_str().unwrap_or_default());
        }
    }
    // Pages often react a moment later, and in several steps.
    let start = Instant::now();
    let mut last = (before.clone(), text.clone());
    let mut since = None;
    let after = loop {
        sleep(POLL).await;
        // A new document may not be there yet.
        let now = match (refs(cdp, true).await, texts(cdp).await) {
            (Ok(refs), Ok(texts)) => (refs, texts),
            (Err(e), _) | (_, Err(e)) if start.elapsed() > 5 * REACTION => return Err(e),
            _ => continue,
        };
        if now != last {
            since = Some(Instant::now());
            last = now;
        }
        let wait = since.map_or(start + REACTION, |at| at + QUIET);
        // An animation never ends.
        if Instant::now() >= wait.min(start + 3 * REACTION) {
            break last;
        }
    };
    Ok(json!({
        "added":missing(&after.0,&before),
        "removed":missing(&before,&after.0),
        "text_added":brief(missing(&after.1,&text),2000),
        "text_removed":brief(missing(&text,&after.1),800),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_changes_are_short_and_start_with_live_regions() {
        let lines = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (a, b) = (lines(&["x", "x", "y"]), lines(&["x", "z", "status: ok"]));
        assert_eq!(missing(&a, &b), ["x", "y"]);
        assert_eq!(brief(missing(&b, &a), 100), ["status: ok", "z"]);
        let long: Vec<_> = (0..50).map(|n| format!("line {n}")).collect();
        let cut = brief(missing(&long, &[]), 30);
        assert_eq!(cut.last().unwrap(), "and 46 more lines");
        assert_eq!(cut.len(), 5);
    }
    #[test]
    fn typed_secrets_are_hidden_even_in_part() {
        let hide = |line: &str| conceal(line.into(), &["pässword1".into()]);
        assert_eq!(hide("you typed pässword1!"), "you typed [REDACTED]!");
        assert_eq!(
            hide("a long line that ends in pässw"),
            "a long line that ends in [REDACTED]"
        );
        assert_eq!(hide("a map"), "a map");
    }
}
