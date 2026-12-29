//! Flattened CDP sessions for ephemeral Moli and Chrome contexts.
use crate::{binding, chrome, fetch};
use anyhow::{Context, Result, ensure};
use chromiumoxide::cdp::browser_protocol::page::{CaptureScreenshotParams, NavigateParams};
use futures_util::{SinkExt, StreamExt};
use hub_capsule::lease::{Job, Lease};
use hub_schema::Config;
use hub_store::Run;
use memcage_core::MemoryBudget;
use reqwest::Url;
use serde_json::{Value, json};
use std::process::Command;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

pub const RECYCLE_AFTER_CONTEXTS: u32 = 25;
pub const H2_TIMEOUT: Duration = Duration::from_secs(15);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Dom,
    Layout,
    Chrome,
}
/// Only explicitly local navigations and unbroken local redirects may access loopback.
async fn permitted_request(
    cfg: &Config,
    p: &Value,
    local: &std::sync::atomic::AtomicBool,
    local_requests: &mut std::collections::HashSet<String>,
) -> bool {
    use std::sync::atomic::Ordering;
    let Ok(url) = Url::parse(p["request"]["url"].as_str().unwrap_or_default()) else {
        return false;
    };
    if !fetch::local(&url) && (p["resourceType"] == "Document" || p["resourceType"].is_null()) {
        local.store(false, Ordering::Release);
    }
    let chain_local = p["redirectedRequestId"]
        .as_str()
        .is_none_or(|id| local_requests.remove(id));
    if fetch::validate(cfg, &url, chain_local && local.load(Ordering::Acquire))
        .await
        .is_err()
    {
        return false;
    }
    if fetch::local(&url)
        && let Some(id) = p["requestId"].as_str()
    {
        // Forgetting a predecessor only makes a redirect more restrictive.
        if local_requests.len() >= 2048 {
            local_requests.clear();
        }
        local_requests.insert(id.to_owned());
    }
    true
}

pub struct Cdp {
    tx: mpsc::Sender<Value>,
    rx: mpsc::Receiver<Value>,
    seq: u64,
    session: Option<String>,
    cfg: Arc<Config>,
    allow_local: Arc<std::sync::atomic::AtomicBool>,
    /// Passwords that were typed. A page may show them at any later time.
    pub(crate) secrets: Vec<String>,
}
impl Cdp {
    pub async fn connect(cfg: Arc<Config>, ws: &str) -> Result<Self> {
        let url = Url::parse(ws)?;
        ensure!(
            url.scheme() == "ws"
                && url.host_str() == Some("127.0.0.1")
                && url.port().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none(),
            "CDP must use local WebSocket"
        );
        let (mut socket, _) = connect_async(ws).await?;
        let (tx, mut commands) = mpsc::channel::<Value>(8);
        let (results, rx) = mpsc::channel(8);
        let allow_local = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let local = allow_local.clone();
        let policy = cfg.clone();
        // Keep servicing interception while the caller is idle between tool calls.
        tokio::spawn(async move {
            let mut local_requests = std::collections::HashSet::<String>::new();
            let mut event_id = 1_000_000_000u64;
            loop {
                let out = tokio::select! {
                    command=commands.recv()=>match command{Some(c)=>c,None=>break},
                    msg=socket.next()=>{
                        let Some(Ok(msg))=msg else{break};
                        let Message::Text(text)=msg else{continue};
                        let Ok(v)=serde_json::from_str::<Value>(&text) else{break};
                        if v["method"]!="Fetch.requestPaused"{
                            if v["id"].as_u64().is_some_and(|i|i<1_000_000_000)&&results.send(v).await.is_err(){break}
                            continue
                        }
                        let p=&v["params"];
                        let ok=permitted_request(&policy,p,&local,&mut local_requests).await;
                        let (method,params)=if ok{("Fetch.continueRequest",json!({"requestId":p["requestId"]}))}
                        else{("Fetch.failRequest",json!({"requestId":p["requestId"],"errorReason":"BlockedByClient"}))};
                        event_id+=1;
                        json!({"id":event_id,"sessionId":v["sessionId"],"method":method,"params":params})
                    }
                };
                if socket
                    .send(Message::Text(out.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        Ok(Self {
            tx,
            rx,
            seq: 0,
            session: None,
            cfg,
            allow_local,
            secrets: vec![],
        })
    }
    pub(crate) async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        let mut request = json!({"id":self.seq,"method":method,"params":params});
        if let Some(session) = &self.session {
            request["sessionId"] = json!(session);
        }
        self.tx
            .send(request)
            .await
            .map_err(|_| anyhow::anyhow!("CDP disconnected"))?;
        while let Some(v) = self.rx.recv().await {
            if v["id"] == self.seq {
                ensure!(v.get("error").is_none(), "{method} failed");
                return Ok(v["result"].clone());
            }
        }
        anyhow::bail!("CDP disconnected")
    }
    pub async fn eval(&mut self, expression: &str) -> Result<Value> {
        let v = self
            .call(
                "Runtime.evaluate",
                json!({"expression":expression,"returnByValue":true,"awaitPromise":true}),
            )
            .await?;
        ensure!(
            v.get("exceptionDetails").is_none(),
            "page evaluation failed"
        );
        Ok(v["result"]["value"].clone())
    }
    /// The address of the current page, if it may be loaded once more. `known` is
    /// the last address that was allowed.
    pub async fn page(&mut self, known: Option<&Url>) -> Result<Url> {
        let href = self.eval("location.href").await?;
        let url = Url::parse(href.as_str().context("missing current URL")?)?;
        // A page that has been elsewhere cannot ask for a new loopback address, and
        // must not get one because of the reload either.
        let allowed = self.allow_local.load(std::sync::atomic::Ordering::Acquire);
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && (allowed || !fetch::local(&url) || known == Some(&url)),
            "the current page cannot be loaded again, pass a url"
        );
        Ok(url)
    }
    pub async fn capture(&mut self) -> Result<String> {
        let url = Url::parse(
            self.eval("location.href")
                .await?
                .as_str()
                .context("missing current URL")?,
        )?;
        ensure!(
            !chrome::sensitive(&self.cfg, &url),
            "capture forbidden on sensitive domain"
        );
        ensure!(
            self.eval(include_str!("mask.js")).await? == true,
            "sensitive fields could not be masked"
        );
        let data = self
            .call(
                "Page.captureScreenshot",
                serde_json::to_value(CaptureScreenshotParams::default())?,
            )
            .await;
        let _ = self
            .eval("document.getElementById('__hub_mask')?.remove()")
            .await;
        let after = self.eval("location.href").await?;
        ensure!(after == url.as_str(), "navigation during screenshot");
        Ok(data?["data"].as_str().context("missing PNG")?.to_string())
    }
    pub async fn hover(&mut self, x: Value, y: Value) -> Result<()> {
        self.call(
            "Input.dispatchMouseEvent",
            json!({"type":"mouseMoved","x":x,"y":y}),
        )
        .await?;
        Ok(())
    }
    pub async fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({"width":width,"height":height,"deviceScaleFactor":1,"mobile":width<600}),
        )
        .await?;
        Ok(())
    }
    pub async fn open(&mut self, url: &Url) -> Result<String> {
        self.allow_local
            .store(fetch::local(url), std::sync::atomic::Ordering::Release);
        fetch::validate(&self.cfg, url, fetch::local(url)).await?;
        self.session = None;
        let ctx = self
            .call(
                "Target.createBrowserContext",
                json!({"disposeOnDetach":true}),
            )
            .await?;
        let context = ctx["browserContextId"]
            .as_str()
            .context("missing context")?;
        let target = self
            .call(
                "Target.createTarget",
                json!({"url":"about:blank","browserContextId":context}),
            )
            .await?;
        let attach = self
            .call(
                "Target.attachToTarget",
                json!({"targetId":target["targetId"],"flatten":true}),
            )
            .await?;
        self.session = Some(
            attach["sessionId"]
                .as_str()
                .context("missing session")?
                .into(),
        );
        self.call(
            "Fetch.enable",
            json!({"patterns":[{"urlPattern":"*","requestStage":"Request"}]}),
        )
        .await?;
        self.call("Page.enable", json!({})).await?;
        let nav = self
            .call(
                "Page.navigate",
                serde_json::to_value(NavigateParams::new(url.as_str()))?,
            )
            .await?;
        ensure!(!nav["errorText"].is_string(), "navigation failed");
        loop {
            if self
                .eval("location.href !== 'about:blank' && document.readyState !== 'loading'")
                .await?
                == true
            {
                break;
            }
            sleep(Duration::from_millis(30)).await;
        }
        Ok(context.into())
    }
}
pub struct Worker {
    pub cdp: Cdp,
    pub mode: Mode,
    pub count: u32,
    pub last: Instant,
    lease: Lease,
    context: Option<String>,
    _profile: tempfile::TempDir,
    pub(crate) remote: bool,
}
impl Worker {
    pub async fn launch(cfg: Arc<Config>, mode: Mode) -> Result<Self> {
        Self::launch_for(cfg, mode, false).await
    }
    pub(crate) async fn launch_for(cfg: Arc<Config>, mode: Mode, remote: bool) -> Result<Self> {
        let dir = chrome::root()?;
        hub_schema::private_dir(&dir)?;
        let profile = tempfile::tempdir_in(&dir)?;
        let port = std::net::TcpListener::bind("127.0.0.1:0")?
            .local_addr()?
            .port();
        let (cmd, mb, ttl) = if mode == Mode::Chrome {
            (
                chrome::command(&cfg, port, profile.path())?,
                cfg.chrome_mb,
                cfg.chrome_idle,
            )
        } else {
            let binary = chrome::discover(&cfg, "moli")?.canonicalize()?;
            let options = binding::probe(&cfg, &binary, profile.path()).await?;
            let mut cmd = Command::new(binary);
            cmd.args(["serve", "--host", "127.0.0.1", "--port", &port.to_string()]);
            if options.blocks_files {
                cmd.arg("--block-host-file-access");
            }
            if mode == Mode::Layout {
                cmd.arg(options.layout.context("this moli has no layout mode")?);
            } else {
                cmd.args(options.dom);
            }
            (cmd, cfg.moli_mb, cfg.moli_idle)
        };
        let mut job = Job::new(cmd, "browser", MemoryBudget::with_hard_limit(mb, ttl))?;
        job.browser(&cfg, profile.path(), remote)?;
        job.run = Run {
            kind: "browser",
            name: format!("{mode:?}").to_lowercase(),
            ..Default::default()
        };
        let mut lease = job.piped(&cfg)?;
        if let Some(mut out) = lease.stdout.take() {
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut out, &mut tokio::io::sink()).await;
            });
        }
        let addr = format!("http://127.0.0.1:{port}/json/version");
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let ws = loop {
            ensure!(!lease.finished(), "browser exited before CDP ready");
            if let Ok(resp) = client.get(&addr).send().await
                && let Ok(v) = resp.json::<Value>().await
                && let Some(ws) = v["webSocketDebuggerUrl"].as_str()
            {
                break ws.to_string();
            }
            sleep(Duration::from_millis(25)).await;
        };
        binding::endpoint(&ws, port)?;
        let cdp = Cdp::connect(cfg, &ws).await?;
        if mode == Mode::Chrome {
            // Check compatibility with the Chrome protocol before opening a context.
            let (browser, mut events) = chromiumoxide::Browser::connect(&ws).await?;
            let handler = tokio::spawn(async move { while events.next().await.is_some() {} });
            let version = browser.version().await;
            handler.abort();
            version?;
        }
        Ok(Self {
            cdp,
            mode,
            count: 0,
            last: Instant::now(),
            lease,
            context: None,
            _profile: profile,
            remote,
        })
    }
    pub async fn navigate(&mut self, url: &Url) -> Result<()> {
        if let Some(id) = self.context.take() {
            self.cdp.session = None;
            self.cdp
                .call(
                    "Target.disposeBrowserContext",
                    json!({"browserContextId":id}),
                )
                .await?;
        }
        self.count += 1;
        self.context = Some(timeout(H2_TIMEOUT, self.cdp.open(url)).await??);
        self.last = Instant::now();
        Ok(())
    }
    pub fn expired(&self) -> bool {
        self.lease.finished() || self.last.elapsed().as_secs() >= self.lease.budget.idle_ttl_secs
    }
    pub fn pid(&self) -> i32 {
        self.lease.handle.pid
    }
    pub async fn close(&mut self) -> Result<()> {
        self.lease.stop().await
    }
}

#[cfg(test)]
mod interception_tests {
    use super::*;
    #[tokio::test]
    async fn navigation_and_subresource_redirects_revoke_loopback() {
        for kind in ["Document", "Script"] {
            let cfg = Config::default();
            let local = std::sync::atomic::AtomicBool::new(true);
            let mut chain = std::collections::HashSet::new();
            for (id, prev, url, expected) in [
                ("a", None, "http://localhost", true),
                ("b", Some("a"), "http://127.0.0.1", true),
                ("c", Some("b"), "https://8.8.8.8", true),
                ("d", Some("c"), "http://[::1]", false),
                ("e", None, "http://127.0.0.1", kind == "Script"),
            ] {
                let p = json!({"resourceType":kind,"requestId":id,"redirectedRequestId":prev,"request":{"url":url}});
                assert_eq!(
                    permitted_request(&cfg, &p, &local, &mut chain).await,
                    expected
                );
            }
        }
    }
}
