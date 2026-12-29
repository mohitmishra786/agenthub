//! Executed by hub bench. Mock runs exercise the same loopback transports.
#[path = "mock.rs"]
pub mod mock;
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hub_schema::Config;
use hub_web::{
    fetch,
    moli::{H2_TIMEOUT, Mode, Worker},
    waterfall::Engine,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::{sleep, timeout};

fn measure(cmd: &str, args: &[&str]) -> Option<String> {
    let res = std::process::Command::new(cmd).args(args).output().ok()?;
    res.status.success().then(|| {
        String::from_utf8_lossy(&res.stdout)
            .trim()
            .chars()
            .take(2048)
            .collect()
    })
}
fn memory(pid: i32) -> Value {
    let pid = pid.to_string();
    let rss = measure("ps", &["-o", "rss=", "-p", &pid]);
    let footprint = if cfg!(target_os = "macos") {
        measure("footprint", &["-p", &pid])
    } else {
        None
    };
    json!({"rss_kib":rss,"footprint":footprint})
}
fn pressure() -> Value {
    if cfg!(target_os = "macos") {
        json!({"memory_pressure":measure("memory_pressure",&["-Q"]),"swap":measure("sysctl",&["vm.swapusage"])})
    } else {
        Value::Null
    }
}
async fn launch(cfg: &Config, mode: Mode) -> Result<Worker> {
    timeout(H2_TIMEOUT, Worker::launch(Arc::new(cfg.clone()), mode)).await?
}
/// Chrome is optional. Report its absence instead of discarding the Moli results.
fn without_chrome(cfg: &Config) -> Option<Value> {
    let missing = hub_web::chrome::discover(cfg, "chrome-headless-shell").is_err();
    missing.then(|| json!({"mode":"Chrome","skipped":"chrome-headless-shell is not installed"}))
}
async fn cold(cfg: &Config, url: &str) -> Result<Value> {
    let mut rows = vec![];
    for mode in [Mode::Dom, Mode::Chrome] {
        if mode == Mode::Chrome
            && let Some(skipped) = without_chrome(cfg)
        {
            rows.push(skipped);
            continue;
        }
        let mut times = vec![];
        let mut runs = vec![];
        for _ in 0..3 {
            let start = Instant::now();
            let mut w = launch(cfg, mode).await?;
            times.push(start.elapsed().as_millis() as u64);
            let pid = w.pid();
            let idle = memory(pid);
            w.navigate(&url.parse()?).await?;
            let active = memory(pid);
            let start = Instant::now();
            w.close().await?;
            sleep(Duration::from_millis(200).saturating_sub(start.elapsed())).await;
            let group = measure("ps", &["-axo", "pgid="]).context("ps failed")?;
            let survivors = group
                .split_whitespace()
                .filter(|s| s.parse::<i32>().ok() == Some(pid))
                .count();
            runs.push(json!({"idle":idle,"active":active,"survivors":survivors}));
            ensure!(survivors == 0, "process group survived teardown");
        }
        times.sort();
        rows.push(json!({"mode":format!("{mode:?}"),"median_ms":times[1],"runs":runs}));
    }
    Ok(json!(rows))
}
async fn hydration(cfg: &Config, urls: &[String]) -> Result<Value> {
    ensure!(urls.len() == 20, "expected exactly 20 hydration URLs");
    let mut times = vec![];
    let mut hits = 0;
    let mut false_negatives = 0;
    for (idx, url) in urls.iter().enumerate() {
        let t = Instant::now();
        let resolved = match fetch::backend().fetch(cfg, url).await {
            Ok((200, body)) => fetch::extract(url, &body)
                .is_ok_and(|t| !t.is_empty() && !t.to_lowercase().contains("enable javascript")),
            _ => false,
        };
        hits += u32::from(resolved);
        false_negatives += u32::from(!resolved && idx < 10);
        times.push(t.elapsed().as_millis() as u64);
    }
    times.sort();
    Ok(
        json!({"urls":20,"resolved":hits,"median_ms":(times[9]+times[10])/2,"static_ssr_false_negative_rate":false_negatives as f64/10.0}),
    )
}
async fn interactions(cfg: &Config, url: &str) -> Result<Value> {
    let mut w = launch(cfg, Mode::Layout).await?;
    w.navigate(&url.parse()?).await?;
    let v=w.cdp.eval("(()=>{const r=document.getElementById('menu').getBoundingClientRect();return {x:r.x+4,y:r.y+4}})()").await?;
    if v.is_object() {
        w.cdp.hover(v["x"].clone(), v["y"].clone()).await?;
    }
    let cases = timeout(H2_TIMEOUT, w.cdp.eval("window.hubCases()")).await??;
    w.close().await?;
    ensure!(
        cases.as_array().is_some_and(|a| a.len() == 6),
        "expected six UI checks"
    );
    Ok(cases)
}
fn pixels(data: &str) -> Result<(u32, u32, Vec<f64>)> {
    let bytes = STANDARD.decode(data)?;
    let mut r = png::Decoder::new(std::io::Cursor::new(bytes)).read_info()?;
    let mut buf = vec![0; r.output_buffer_size().context("image too big")?];
    let info = r.next_frame(&mut buf)?;
    let stride = info.color_type.samples();
    ensure!(
        stride >= 3 && info.bit_depth == png::BitDepth::Eight,
        "expected 8-bit RGB(A)"
    );
    let y = buf[..info.buffer_size()]
        .chunks_exact(stride)
        .map(|c| 0.299 * c[0] as f64 + 0.587 * c[1] as f64 + 0.114 * c[2] as f64)
        .collect();
    Ok((info.width, info.height, y))
}
fn ssim(a: &str, b: &str) -> Result<f64> {
    let (w, h, x) = pixels(a)?;
    let (w2, h2, y) = pixels(b)?;
    ensure!((w, h) == (w2, h2), "different screenshot dimensions");
    let mut sum = 0.;
    let mut blocks = 0;
    for top in (0..h).step_by(8) {
        for left in (0..w).step_by(8) {
            let (mut sx, mut sy, mut xx, mut yy, mut xy, mut n) = (0., 0., 0., 0., 0., 0.);
            for j in top..(top + 8).min(h) {
                for i in left..(left + 8).min(w) {
                    let idx = (j * w + i) as usize;
                    let (a, b) = (x[idx], y[idx]);
                    sx += a;
                    sy += b;
                    xx += a * a;
                    yy += b * b;
                    xy += a * b;
                    n += 1.;
                }
            }
            let (mx, my) = (sx / n, sy / n);
            sum += (2. * mx * my + 6.5025) * (2. * (xy / n - mx * my) + 58.5225)
                / ((mx * mx + my * my + 6.5025) * (xx / n + yy / n - mx * mx - my * my + 58.5225));
            blocks += 1;
        }
    }
    Ok(sum / blocks as f64)
}
async fn fidelity(cfg: &Config, base: &str) -> Result<Value> {
    if let Some(skipped) = without_chrome(cfg) {
        return Ok(skipped);
    }
    let mut a = launch(cfg, Mode::Layout).await?;
    let mut b = launch(cfg, Mode::Chrome).await?;
    let mut scores = vec![];
    for page in 0..5 {
        let url = format!("{base}/page/{page}").parse()?;
        for (width, height) in [(1440, 900), (390, 844)] {
            let mut images = vec![];
            for browser in [&mut a, &mut b] {
                browser.navigate(&url).await?;
                browser.cdp.resize(width, height).await?;
                images.push(timeout(H2_TIMEOUT, browser.cdp.capture()).await??);
            }
            scores.push(json!({"page":page,"width":width,"height":height,"ssim":ssim(&images[0],&images[1])?,"memory":memory(a.pid())}));
        }
    }
    a.close().await?;
    b.close().await?;
    Ok(json!(scores))
}
async fn soak(cfg: &Config, url: &str) -> Result<Value> {
    let engine = Engine::new(cfg.clone());
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let engine = engine.clone();
        let url = url.to_string();
        tasks.spawn(async move {
            let mut size = 0;
            for step in 0..20 {
                let page = engine
                    .call("ui_inspect", &json!({"url":url,"layout":true}))
                    .await?;
                size += page.to_string().len();
                if step % 4 == 0 {
                    engine.call("ui_screenshot", &json!({})).await?;
                }
            }
            Ok::<_, anyhow::Error>(size)
        });
    }
    let mut total = 0;
    let mut fd_peak = 0;
    while !tasks.is_empty() {
        tokio::select! {
            Some(t)=tasks.join_next()=>total+=t??,
            _=sleep(Duration::from_millis(250))=>{
                if let Some(pid)=engine.pid().await{
                    let files=if cfg!(target_os="macos"){
                        measure("lsof",&["-Fp","-Ff","-p",&pid.to_string()]).map(|s|s.lines().filter(|s|s.starts_with('f')).count())
                    }else{std::fs::read_dir(format!("/proc/{pid}/fd")).ok().map(|d|d.count())};
                    fd_peak=fd_peak.max(files.unwrap_or_default());
                }
            }
        }
    }
    let active = pressure();
    sleep(Duration::from_secs(cfg.moli_idle) + Duration::from_millis(500)).await;
    let reaped = engine.pid().await.is_none();
    engine.shutdown().await?;
    Ok(
        json!({"navigations":80,"screenshots":20,"inspect_tokens_estimate":total/80/4,"peak_observed_fds":fd_peak,"pressure":active,"reaped":reaped}),
    )
}
/// Take screenshots without an address: of a page without layout, of the page
/// that this painted, and after the idle browser is gone.
async fn escalation(cfg: &Config, url: &str) -> Result<Value> {
    let engine = Engine::new(cfg.clone());
    let refused = engine.call("ui_screenshot", &json!({})).await;
    ensure!(refused.is_err(), "a screenshot needs a page");
    engine.call("ui_inspect", &json!({"url":url})).await?;
    let mut rendered = vec![];
    for step in 0..3 {
        if step == 2 {
            engine.shutdown().await?;
        }
        let shot = engine.call("ui_screenshot", &json!({})).await?;
        ensure!(shot["png"].is_string(), "missing screenshot");
        rendered.push(shot["re_rendered"] == true);
    }
    ensure!(rendered == [true, false, true], "unexpected: {rendered:?}");
    engine.shutdown().await?;
    let click = json!({"actions":[{"op":"click","ref":"@e1"}]});
    let refused = engine.call("ui_act", &click).await;
    ensure!(refused.is_err(), "an action needs an open page");
    Ok(json!({"re_rendered":rendered}))
}
pub async fn run(mut cfg: Config, mock: bool, urls: Option<&Path>) -> Result<Value> {
    let tmp = tempfile::tempdir()?;
    if mock {
        mock::configure(&mut cfg, tmp.path())?;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        use axum::{Router, extract::Path, response::Html, routing::get};
        let app = Router::new()
            .route(
                "/vendor/react.js",
                get(|| async {
                    (
                        [("content-type", "application/javascript")],
                        include_str!("vendor/react.js"),
                    )
                }),
            )
            .route(
                "/vendor/react-dom.js",
                get(|| async {
                    (
                        [("content-type", "application/javascript")],
                        include_str!("vendor/react-dom.js"),
                    )
                }),
            )
            .route(
                "/vendor/tailwind.css",
                get(|| async {
                    (
                        [("content-type", "text/css")],
                        include_str!("vendor/tailwind.css"),
                    )
                }),
            )
            .route(
                "/sample/{id}",
                get(|Path(id): Path<usize>| async move {
                    Html(match id / 5 {
                        0 => "<h1>Reference documentation</h1>",
                        1 => r#"<script id="__NEXT_DATA__">{"title":"Hello"}</script>"#,
                        2 => "<div id='root'></div>",
                        _ => "<noscript>Enable JavaScript</noscript>",
                    })
                }),
            )
            .route(
                "/page/{id}",
                get(|| async { Html(include_str!("fixture.html")) }),
            );
        let _ = axum::serve(listener, app).await;
    });
    let list: Vec<String> = if let Some(path) = urls {
        std::fs::read_to_string(path)?
            .lines()
            .map(str::to_owned)
            .collect()
    } else {
        (0..20).map(|i| format!("{base}/sample/{i}")).collect()
    };
    let url = format!("{base}/page/0");
    let baseline = pressure();
    let cold = cold(&cfg, &url).await.context("cold start")?;
    let hydration = hydration(&cfg, &list).await?;
    let ui = interactions(&cfg, &url).await.context("interactions")?;
    let scores = fidelity(&cfg, &base).await.context("screenshots")?;
    let escalation = escalation(&cfg, &url).await.context("escalation")?;
    let soak = soak(&cfg, &url).await.context("soak")?;
    server.abort();
    Ok(
        json!({"mock":mock,"baseline":baseline,"cold":cold,"hydration":hydration,"interactions":ui,"fidelity":scores,"escalation":escalation,"soak":soak}),
    )
}
