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

/// The current page. Its address outlives an idle browser.
struct Page {
    url: Url,
    mode: Mode,
}
#[derive(Default)]
struct Slot {
    worker: Option<Worker>,
    page: Option<Page>,
}
impl Slot {
    async fn close(&mut self) -> Result<()> {
        match self.worker.take() {
            Some(mut worker) => worker.close().await,
            None => Ok(()),
        }
    }
    fn running(&self) -> Option<&Worker> {
        self.worker.as_ref().filter(|w| !w.expired())
    }
    /// Remember where the page is now. Clicks and scripts can change it.
    async fn remember(&mut self) -> Result<()> {
        let worker = self.worker.as_mut().context("no browser")?;
        let known = self.page.as_ref().map(|page| &page.url);
        let url = worker.cdp.page(known).await?;
        let mode = worker.mode;
        self.page = Some(Page { url, mode });
        Ok(())
    }
}
#[derive(Clone)]
pub struct Engine {
    cfg: Arc<Config>,
    slot: Arc<Mutex<Slot>>,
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
        let slot = Arc::new(Mutex::new(Slot::default()));
        let weak = Arc::downgrade(&slot);
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_millis(250)).await;
                let Some(slot) = weak.upgrade() else { break };
                let mut slot = slot.lock().await;
                if slot.worker.as_ref().is_some_and(Worker::expired) {
                    let _ = slot.close().await;
                }
            }
        });
        Self {
            cfg: Arc::new(cfg),
            slot,
        }
    }
    pub async fn pid(&self) -> Option<i32> {
        self.slot.lock().await.worker.as_ref().map(Worker::pid)
    }
    pub async fn shutdown(&self) -> Result<()> {
        self.slot.lock().await.close().await
    }
    pub async fn call(&self, name: &str, v: &Value) -> Result<Value> {
        let start = Instant::now();
        let result = self.run(name, v).await;
        let elapsed = start.elapsed();
        let mut tier = result
            .as_ref()
            .ok()
            .and_then(|v| Some(v["tier"].as_str()?.to_lowercase()));
        if tier.is_none() && name.starts_with("ui_") {
            let slot = self.slot.lock().await;
            tier = slot
                .worker
                .as_ref()
                .map(|w| format!("{:?}", w.mode).to_lowercase());
        }
        // A statistic is no reason to lose the answer.
        let _ = Store::open(&self.cfg.home)
            .and_then(|s| s.timing("web", name, tier.as_deref(), elapsed, result.is_ok()));
        result
    }
    async fn run(&self, name: &str, v: &Value) -> Result<Value> {
        if name == "web_search" {
            return search::search(&self.cfg, v["query"].as_str().context("query required")?).await;
        }
        let slot = &mut *self.slot.lock().await;
        let current = name == "ui_screenshot" && v["url"].is_null();
        let painted = slot.running().is_some_and(|w| w.mode != Mode::Dom);
        if name == "ui_act" || (current && painted) {
            ensure!(slot.page.is_some(), "inspect a page first");
            ensure!(
                slot.running().is_some(),
                "the page was closed while idle, inspect it again"
            );
            let result = timeout(H2_TIMEOUT, async {
                let w = slot.worker.as_mut().context("no browser")?;
                w.last = Instant::now();
                let value = Self::interact(w, name, v, &self.cfg).await;
                let _ = slot.remember().await;
                value
            })
            .await;
            if result.is_err() {
                slot.close().await?;
            }
            return result?;
        }
        let raw = v["url"].as_str();
        let url = if current {
            self.reload(slot).await?
        } else {
            Url::parse(raw.context("url required")?)?
        };
        let raw = raw.unwrap_or_default();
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
        // A page can open connections that nobody checks, such as WebRTC.
        ensure!(
            !remote || self.cfg.hosts.is_none(),
            "with the network `allowlist`, a browser opens only listed ports of localhost, and web_fetch reads pages without one"
        );
        let mut errors = vec![];
        let paint = name == "ui_screenshot" || v["layout"] == true;
        let modes = match &slot.page {
            Some(page) if current && page.mode == Mode::Chrome => vec![Mode::Chrome],
            _ => modes(&self.cfg, &url, &reason, paint),
        };
        for mode in modes {
            if slot.worker.as_ref().is_some_and(|w| {
                w.mode != mode
                    || w.remote != remote
                    || w.expired()
                    || (mode != Mode::Chrome && w.count >= RECYCLE_AFTER_CONTEXTS)
            }) {
                slot.close().await?;
            }
            let run = async {
                if slot.worker.is_none() {
                    slot.worker = Some(Worker::launch_for(self.cfg.clone(), mode, remote).await?)
                }
                let w = slot.worker.as_mut().context("no browser")?;
                w.navigate(&url).await?;
                let value = Self::interact(w, name, v, &self.cfg).await?;
                // This address was checked. A redirect can lead to another one.
                let url = url.clone();
                slot.page = Some(Page { url, mode });
                let _ = slot.remember().await;
                Ok::<_, anyhow::Error>(value)
            };
            match timeout(H2_TIMEOUT, run).await {
                Ok(Ok(mut value)) => {
                    if current {
                        value["re_rendered"] = true.into();
                        value["note"] = "The page was loaded again. Clicks and typed values from before are not in this image, and old refs are invalid.".into();
                    }
                    return Ok(value);
                }
                Ok(Err(e)) => errors.push(format!("{mode:?}: {e}")),
                Err(_) => errors.push(format!("{mode:?} timed out")),
            }
            slot.close().await?;
        }
        anyhow::bail!("{}", clean(&errors.join("; ")))
    }
    /// Find the address for a screenshot of a page without a painted browser.
    /// Only the address is used again, never the actions on the page.
    async fn reload(&self, slot: &mut Slot) -> Result<Url> {
        if slot.running().is_some() {
            timeout(H2_TIMEOUT, slot.remember()).await??;
        }
        let page = slot.page.as_ref().context("inspect a page first")?;
        ensure!(
            !chrome::sensitive(&self.cfg, &page.url),
            "capture forbidden on sensitive domain"
        );
        Ok(page.url.clone())
    }
    async fn interact(w: &mut Worker, name: &str, v: &Value, cfg: &Config) -> Result<Value> {
        match name {
            "web_fetch" => {
                let text = w.cdp.eval("document.body.innerText").await?;
                let text = text.as_str().context("no page text")?;
                ensure!(!text.trim().is_empty(), "empty rendered page");
                Ok(json!({"text":clean(&w.cdp.conceal(text)),"tier":format!("{:?}",w.mode)}))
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
