//! A single bounded browser slot per server. Reap independently of new requests.
use crate::{
    a11y, chrome, fetch,
    moli::{H2_TIMEOUT, Mode, RECYCLE_AFTER_CONTEXTS, Worker},
    search,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hub_redact::{clean, scrub};
use hub_schema::Config;
use hub_store::Store;
use reqwest::Url;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::Mutex,
    time::{sleep, timeout},
};

#[derive(Clone)]
pub struct Engine {
    cfg: Arc<Config>,
    slot: Arc<Mutex<Option<Worker>>>,
}
pub fn modes(cfg: &Config, url: &Url, reason: &str, paint: bool) -> Vec<Mode> {
    let hints = format!("{url} {reason}").to_lowercase();
    if chrome::sensitive(cfg, url)
        || [
            "oauth",
            "cloudflare",
            "animation",
            "svg",
            "webfont",
            "iframe",
            "timer",
        ]
        .iter()
        .any(|s| hints.contains(s))
    {
        vec![Mode::Chrome]
    } else if paint {
        vec![Mode::Layout, Mode::Chrome]
    } else {
        vec![Mode::Dom, Mode::Layout, Mode::Chrome]
    }
}
impl Engine {
    pub fn new(cfg: Config) -> Self {
        let slot = Arc::new(Mutex::new(None::<Worker>));
        let weak = Arc::downgrade(&slot);
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_millis(250)).await;
                let Some(slot) = weak.upgrade() else { break };
                let mut guard = slot.lock().await;
                if guard.as_ref().is_some_and(Worker::expired)
                    && let Some(mut w) = guard.take()
                {
                    let _ = w.close().await;
                }
            }
        });
        Self {
            cfg: Arc::new(cfg),
            slot,
        }
    }
    pub async fn pid(&self) -> Option<i32> {
        self.slot.lock().await.as_ref().map(Worker::pid)
    }
    pub async fn shutdown(&self) -> Result<()> {
        if let Some(mut w) = self.slot.lock().await.take() {
            w.close().await?
        }
        Ok(())
    }
    pub async fn call(&self, name: &str, v: &Value) -> Result<Value> {
        if name == "web_search" {
            return search::search(&self.cfg, v["query"].as_str().context("query required")?).await;
        }
        let mut slot = self.slot.lock().await;
        if name == "ui_act" || (name == "ui_screenshot" && v["url"].is_null()) {
            let w = slot.as_mut().context("inspect a page first")?;
            w.last = Instant::now();
            // Loading the page again with layout would lose the state of this one.
            ensure!(
                name == "ui_act" || w.mode != Mode::Dom,
                "the current page has no layout, pass a url or inspect it with layout first"
            );
            let result = timeout(H2_TIMEOUT, Self::interact(w, name, v, &self.cfg)).await;
            if result.is_err()
                && let Some(mut expired) = slot.take()
            {
                expired.close().await?;
            }
            return result?;
        }
        let raw = v["url"].as_str().context("url required")?;
        let url = Url::parse(raw)?;
        fetch::validate(&self.cfg, &url, fetch::local(&url)).await?;
        let mut reason = v["reason"].as_str().unwrap_or_default().to_owned();
        if name == "web_fetch" {
            let k = format!("url:{raw}");
            if let Some(bytes) = Store::open(&self.cfg.home)?.cached(&k)? {
                return Ok(json!({"text":clean(&String::from_utf8(bytes)?),"tier":"cache"}));
            }
            if let Ok((code, html)) = fetch::backend().fetch(&self.cfg, raw).await {
                if html.contains("cf-chl-") || html.contains("challenges.cloudflare.com") {
                    reason = "cloudflare".into()
                } else if (200..300).contains(&code)
                    && let Ok(text) = fetch::extract(raw, &html)
                    && !text.trim().is_empty()
                    && !text.to_lowercase().contains("enable javascript")
                {
                    let body = scrub(&text);
                    Store::open(&self.cfg.home)?.cache(&k, &body, self.cfg.cache_secs)?;
                    return Ok(json!({"tier":"fetch","text":body.as_str()}));
                }
            }
        }
        let remote = !fetch::local(&url);
        let mut errors = vec![];
        for mode in modes(
            &self.cfg,
            &url,
            &reason,
            name == "ui_screenshot" || v["layout"] == true,
        ) {
            if slot.as_ref().is_some_and(|w| {
                w.mode != mode
                    || w.remote != remote
                    || w.expired()
                    || (mode != Mode::Chrome && w.count >= RECYCLE_AFTER_CONTEXTS)
            }) && let Some(mut w) = slot.take()
            {
                w.close().await?
            }
            let run = async {
                if slot.is_none() {
                    *slot = Some(Worker::launch_for(self.cfg.clone(), mode, remote).await?)
                }
                let w = slot.as_mut().unwrap();
                w.navigate(&url).await?;
                Self::interact(w, name, v, &self.cfg).await
            };
            match timeout(H2_TIMEOUT, run).await {
                Ok(Ok(value)) => return Ok(value),
                Ok(Err(e)) => errors.push(format!("{mode:?}: {e}")),
                Err(_) => errors.push(format!("{mode:?} timed out")),
            }
            if let Some(mut w) = slot.take() {
                w.close().await?
            }
        }
        anyhow::bail!("{}", clean(&errors.join("; ")))
    }
    async fn interact(w: &mut Worker, name: &str, v: &Value, cfg: &Config) -> Result<Value> {
        match name {
            "web_fetch" => {
                let text = w.cdp.eval("document.body.innerText").await?;
                let text = text.as_str().context("no page text")?;
                ensure!(!text.trim().is_empty(), "empty rendered page");
                Ok(json!({"text":clean(text),"tier":format!("{:?}",w.mode)}))
            }
            "ui_inspect" => a11y::inspect(&mut w.cdp, cfg).await,
            "ui_act" => {
                a11y::act(
                    &mut w.cdp,
                    v["actions"].as_array().context("actions required")?,
                )
                .await
            }
            "ui_screenshot" => {
                if let (Some(width), Some(height)) = (v["width"].as_u64(), v["height"].as_u64()) {
                    ensure!(width <= 4096 && height <= 4096, "viewport too large");
                    w.cdp.resize(width as u32, height as u32).await?;
                }
                let png = w.cdp.capture().await?;
                ensure!(
                    STANDARD.decode(&png)?.starts_with(b"\x89PNG\r\n\x1a\n"),
                    "invalid screenshot"
                );
                Ok(json!({"png":png}))
            }
            _ => anyhow::bail!("unknown browser tool"),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_escalation() {
        let c = Config::default();
        let u = Url::parse("http://localhost").unwrap();
        assert_eq!(modes(&c, &u, "iframe", false), vec![Mode::Chrome]);
        assert_eq!(modes(&c, &u, "", true)[0], Mode::Layout);
        assert!(!chrome::sensitive(&c, &u));
        assert!(chrome::sensitive(
            &c,
            &Url::parse("https://auth.example.org").unwrap()
        ));
    }
}
