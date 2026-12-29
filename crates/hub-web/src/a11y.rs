//! Bound interactive output; retain scrubbed full DOM by hash.
use crate::moli::Cdp;
use anyhow::{Context, Result, ensure};
use hub_redact::{clean, scrub};
use hub_schema::Config;
use hub_store::Store;
use serde_json::{Value, json};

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
        let text = clean(item.as_str().context("invalid node")?);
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
    let body = scrub(dom.as_str().context("missing DOM")?);
    let id = Store::open(&cfg.home)?.put(&body)?;
    Ok(json!({"refs":lines,"blob":id}))
}
pub async fn act(cdp: &mut Cdp, actions: &[Value]) -> Result<Value> {
    ensure!((1..=20).contains(&actions.len()), "expected 1–20 actions");
    let before = refs(cdp, false)
        .await
        .context("inspect this page first, refs belong to one document")?;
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
            ensure!(v == true, "blocked, stale or unsupported action")
        }
    }
    let after = refs(cdp, true).await?;
    Ok(
        json!({"added":after.iter().filter(|s|!before.contains(s)).collect::<Vec<_>>(),"removed":before.iter().filter(|s|!after.contains(s)).collect::<Vec<_>>()}),
    )
}
