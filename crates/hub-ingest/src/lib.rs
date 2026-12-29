//! Ingest on loopback. Acknowledge only after durable storage.
use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use hub_redact::scrub;
use hub_schema::Config;
use hub_store::{Record, Store};
use opentelemetry_proto::tonic::collector::{
    logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
    trace::v1::ExportTraceServiceRequest,
};
use prost::Message;
use serde_json::Value;
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
mod facts;
mod history;
pub mod rebuild;
pub mod tail;
mod usage;
/// Telemetry is only ever received from this machine.
pub const fn otlp_address(port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
}
/// Start of the name of folders where a model only summarizes another session. What
/// happens there is no work of the user.
pub const CHECKPOINTS: &str = "agenthub-checkpoint-";
/// Runs after each pass over the logs. Handoffs are in a crate that depends on this one.
pub static AFTER: std::sync::OnceLock<fn(&Config) -> Result<()>> = std::sync::OnceLock::new();
/// Time for each harness before the next one gets its turn.
const SLICE: Duration = Duration::from_secs(1);
struct Batch {
    signal: String,
    body: Bytes,
    proto: bool,
    ack: oneshot::Sender<StatusCode>,
}
#[derive(Clone)]
struct Queue {
    tx: mpsc::Sender<Batch>,
    drops: Arc<AtomicU64>,
}
fn decode(signal: &str, body: &[u8], proto: bool) -> Result<Value> {
    let field = match signal {
        "traces" => "resourceSpans",
        "logs" => "resourceLogs",
        "metrics" => "resourceMetrics",
        _ => anyhow::bail!("unknown signal"),
    };
    let v = if proto {
        match signal {
            "traces" => serde_json::to_value(ExportTraceServiceRequest::decode(body)?)?,
            "logs" => serde_json::to_value(ExportLogsServiceRequest::decode(body)?)?,
            _ => serde_json::to_value(ExportMetricsServiceRequest::decode(body)?)?,
        }
    } else {
        serde_json::from_slice(body)?
    };
    ensure!(
        v.is_object() && (v.get(field).is_some_and(Value::is_array) || v == serde_json::json!({})),
        "invalid OTLP envelope"
    );
    Ok(v)
}
fn persist(store: &Store, b: &Batch) -> StatusCode {
    let Ok(v) = decode(&b.signal, &b.body, b.proto) else {
        return StatusCode::BAD_REQUEST;
    };
    let body = scrub(&v.to_string());
    let source = format!("otlp/{}", b.signal);
    // In one transaction, so that a request that fails is counted when it is repeated.
    let result = store.batch(|| {
        let usage = usage::count(store, &v)?;
        facts::telemetry(store, &v)?;
        store.append(Record {
            source: &source,
            offset: store.checkpoint(&source)? + 1,
            origin: &source,
            session: "otlp",
            tokens_in: usage.counted.0,
            tokens_out: usage.counted.1,
            observed: usage.observed,
            truncated: false,
            payload: &body,
        })
    });
    if result.is_ok() {
        StatusCode::OK
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}
async fn receive(
    State(q): State<Queue>,
    Path(signal): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<([(&'static str, &'static str); 1], &'static str), StatusCode> {
    if !matches!(signal.as_str(), "logs" | "metrics" | "traces") {
        return Err(StatusCode::NOT_FOUND);
    }
    let proto = match headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
    {
        Some("application/x-protobuf") => true,
        Some("application/json") => false,
        _ => return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    };
    let (ack, rx) = oneshot::channel();
    if q.tx
        .try_send(Batch {
            signal,
            body,
            proto,
            ack,
        })
        .is_err()
    {
        q.drops.fetch_add(1, Ordering::Relaxed);
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    match rx.await {
        Ok(StatusCode::OK) => Ok(if proto {
            ([("content-type", "application/x-protobuf")], "")
        } else {
            ([("content-type", "application/json")], "{}")
        }),
        Ok(status) => Err(status),
        Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}
pub fn router(store: Store) -> Router {
    let (tx, mut rx) = mpsc::channel::<Batch>(4);
    let drops = Arc::new(AtomicU64::new(0));
    let counter = drops.clone();
    std::thread::spawn(move || {
        while let Some(b) = rx.blocking_recv() {
            let status = persist(&store, &b);
            let n = counter.swap(0, Ordering::Relaxed);
            if n > 0 {
                let _ = store.db.execute("UPDATE drops SET n=n+?", [n as i64]);
            }
            let _ = b.ack.send(status);
        }
    });
    Router::new()
        .route("/v1/{signal}", post(receive))
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .with_state(Queue { tx, drops })
}
/// Give freed memory back after a burst. The allocator of macOS keeps it otherwise,
/// and it counts as memory of the idle daemon.
fn release_memory() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: a null zone means all zones and a goal of 0 as much as possible.
        // The function only touches free memory and may be called at any time.
        unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
    }
}
pub async fn serve(cfg: Config, dry: bool) -> Result<()> {
    let address = otlp_address(cfg.otlp_port);
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .with_context(|| format!("cannot listen on {address}"))?;
    println!("OTLP: http://{}", listener.local_addr()?);
    let app = router(Store::open(&cfg.home)?);
    // Exiting waits for blocking tasks, so a scan has to notice the shutdown.
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    tokio::spawn(async move {
        let cfg = Arc::new(cfg);
        // Something changed since the archive was last tidied up.
        let mut backlog = true;
        let mut tidied = std::time::Instant::now();
        while !stopped.load(Ordering::Acquire) {
            let (c, s) = (cfg.clone(), stopped.clone());
            let caught_up = match tokio::task::spawn_blocking(move || {
                let done = tail::pass(&c, dry, Some(SLICE), Some(&s));
                if let Some(after) = AFTER.get().filter(|_| !dry)
                    && let Err(e) = after(&c)
                {
                    eprintln!("handoff of a stopped session failed: {e:#}");
                }
                done
            })
            .await
            {
                Ok(Ok(done)) => done,
                other => {
                    match other {
                        Ok(Err(e)) => eprintln!("log scan failed: {e:#}"),
                        _ => eprintln!("log scan failed"),
                    }
                    true
                }
            };
            if caught_up {
                if !dry
                    && (backlog || tidied.elapsed() >= Duration::from_secs(300))
                    && !stopped.load(Ordering::Acquire)
                {
                    let (c, s) = (cfg.clone(), stopped.clone());
                    let more = tokio::task::spawn_blocking(move || {
                        let end = std::time::Instant::now() + SLICE;
                        let more = tail::tidy(&c, || {
                            std::time::Instant::now() >= end || s.load(Ordering::Acquire)
                        });
                        release_memory();
                        more
                    })
                    .await;
                    tidied = std::time::Instant::now();
                    backlog = matches!(more, Ok(Ok(true)));
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            } else {
                backlog = true;
            }
        }
    });
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            stop.store(true, Ordering::Release);
        })
        .await?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    #[tokio::test]
    async fn routes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = router(Store::open(dir.path())?);
        for signal in ["traces", "metrics", "logs"] {
            for (ct, body, status) in [
                ("application/json", "{}", 200),
                ("application/x-protobuf", "", 200),
                ("application/json", "invalid", 400),
                ("text/html", "", 415),
            ] {
                let req = Request::post(format!("/v1/{signal}"))
                    .header("content-type", ct)
                    .body(Body::from(body))?;
                assert_eq!(app.clone().oneshot(req).await?.status(), status);
            }
        }
        Ok(())
    }

    fn send(store: &Store, signal: &str, body: &Value) {
        let (ack, _) = oneshot::channel();
        let batch = Batch {
            signal: signal.into(),
            body: body.to_string().into(),
            proto: false,
            ack,
        };
        assert_eq!(persist(store, &batch), StatusCode::OK);
    }
    fn attributes(values: &[(&str, i64)]) -> Value {
        values
            .iter()
            .map(|(k, v)| serde_json::json!({"key":k,"value":{"intValue":v.to_string()}}))
            .collect()
    }
    fn span(service: &str, id: &str) -> Value {
        serde_json::json!({"resourceSpans":[{
            "resource":{"attributes":[{"key":"service.name","value":{"stringValue":service}}]},
            "scopeSpans":[{"spans":[{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":id,"name":"chat",
                "attributes":attributes(&[("gen_ai.usage.input_tokens",100),("gen_ai.usage.output_tokens",7)])}]}]}]})
    }
    fn event(service: &str, names: [&str; 2], id: &str) -> Value {
        serde_json::json!({"resourceLogs":[{
            "resource":{"attributes":[{"key":"service.name","value":{"stringValue":service}}]},
            "scopeLogs":[{"logRecords":[{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":id,"timeUnixNano":"1",
                "attributes":attributes(&[(names[0],100),(names[1],7)])}]}]}]})
    }
    /// Sums of counted and of observed input and output tokens.
    fn totals(store: &Store) -> Result<[i64; 4]> {
        Ok(store.db.query_row(
            "SELECT sum(tin),sum(tout),sum(observed_in),sum(observed_out) FROM records",
            [],
            |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]),
        )?)
    }
    #[test]
    fn logs_and_telemetry_of_one_harness_count_once() -> Result<()> {
        use hub_schema::HarnessKind;
        let log = r#"{"sessionId":"s","message":{"id":"m","usage":{"input_tokens":100,"output_tokens":7}}}"#;
        let usage = ["input_tokens", "output_tokens"];
        let mut results = vec![];
        for order in [
            ["log", "span", "event"],
            ["span", "event", "log"],
            ["event", "log", "span"],
        ] {
            let dir = tempfile::tempdir()?;
            let store = Store::open(&dir.path().join("state"))?;
            let path = dir.path().join("a.jsonl");
            std::fs::write(&path, format!("{log}\n"))?;
            // The second round repeats everything, as after a lost answer.
            for step in order.iter().chain(&order) {
                match *step {
                    "log" => tail::tail(&store, HarnessKind::ClaudeCode, &path, false, false)?,
                    "span" => send(&store, "traces", &span("claude-code", "b7ad6b7169203331")),
                    _ => send(
                        &store,
                        "logs",
                        &event("claude-code", usage, "b7ad6b7169203332"),
                    ),
                }
            }
            results.push(totals(&store)?);
            let stats = store.stats()?;
            let claude = &stats["by_source"][0];
            assert_eq!(
                (&claude["origin"], &claude["tokens_in"]),
                (&"claude".into(), &100.into())
            );
            assert_eq!(stats["span_count"], 1);
        }
        assert_eq!(results, [[100, 7, 200, 14]; 3]);
        Ok(())
    }
    #[test]
    fn telemetry_of_other_services_counts_each_span_once() -> Result<()> {
        let names = ["gen_ai.usage.input_tokens", "gen_ai.usage.output_tokens"];
        for spans_first in [true, false] {
            let dir = tempfile::tempdir()?;
            let store = Store::open(dir.path())?;
            let trace = span("my-agent", "00f067aa0ba902b7");
            // The event describes the same request as the span.
            let log = event("my-agent", names, "00F067AA0BA902B7");
            for _ in 0..2 {
                if spans_first {
                    send(&store, "traces", &trace);
                    send(&store, "logs", &log);
                } else {
                    send(&store, "logs", &log);
                    send(&store, "traces", &trace);
                }
            }
            assert_eq!(totals(&store)?, [100, 7, 0, 0]);
            // Not a harness, only a similar name, and without a span.
            send(&store, "logs", &event("claudette", names, ""));
            assert_eq!(totals(&store)?, [200, 14, 0, 0]);
        }
        Ok(())
    }
    #[test]
    fn telemetry_adds_accounts_and_exact_times() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let list = |values: &[(&str, &str)]| -> Value {
            let one =
                |(k, v): &(&str, &str)| serde_json::json!({"key":k,"value":{"stringValue":v}});
            values.iter().map(one).collect()
        };
        let resource = list(&[
            ("service.name", "claude-code"),
            ("agenthub.auth_mode", "api_key"),
            ("agenthub.profile", "work"),
        ]);
        let logs = serde_json::json!({"resourceLogs":[{"resource":{"attributes":resource},"scopeLogs":[{"logRecords":[
            {"timeUnixNano":"1","attributes":list(&[("event.name","tool_result"),("session.id","s1"),("tool_name","Bash"),
                ("tool_use_id","toolu_1"),("duration_ms","120"),("success","true")])},
            {"timeUnixNano":"2","attributes":list(&[("event.name","hook_execution_complete"),("session.id","s1"),
                ("hook_event","PostToolUse"),("total_duration_ms","30")])}]}]}]});
        let metrics = serde_json::json!({"resourceMetrics":[{"resource":{"attributes":resource},"scopeMetrics":[{"metrics":[
            {"name":"claude_code.token.usage","sum":{"dataPoints":[{"asDouble":5.0,"attributes":list(&[("session.id","s2")])}]}}]}]}]});
        let path = dir.path().join("a.jsonl");
        // The log also measures the wait for a permission, and names another account.
        let rows = [
            r#"{"type":"api-request-route","sessionId":"s1","credential":"login"}"#,
            r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-12-29T00:00:00.000Z","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}]}}"#,
            r#"{"type":"user","sessionId":"s1","timestamp":"2026-12-29T00:01:00.000Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1"}]}}"#,
        ];
        std::fs::write(&path, rows.join("\n") + "\n")?;
        for _ in 0..2 {
            send(&store, "logs", &logs);
            send(&store, "metrics", &metrics);
            tail::tail(
                &store,
                hub_schema::HarnessKind::ClaudeCode,
                &path,
                false,
                false,
            )?;
        }
        let calls: (i64, i64, bool) =
            store
                .db
                .query_row("SELECT count(*),max(ms),max(ok) FROM tool_calls", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
        assert_eq!(calls, (1, 120, true));
        let hooks: (i64, f64) = store.db.query_row(
            "SELECT count(*),max(ms) FROM timings WHERE kind='harness_hook'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(hooks, (1, 30.0));
        let accounts: String = store.db.query_row(
            "SELECT group_concat(session||auth_mode||profile) FROM session_info ORDER BY session",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(accounts, "s1api_keywork,s2api_keywork");
        assert_eq!(totals(&store)?, [0; 4]);
        Ok(())
    }
    #[test]
    fn harness_names_are_recognized() {
        for (name, known) in [
            ("claude-code", true),
            ("codex_cli_rs", true),
            ("gemini-cli", true),
            ("OpenCode", true),
            ("claudette", false),
            ("my-codex", false),
        ] {
            assert_eq!(
                usage::harness(&span(name, "1")["resourceSpans"][0]["resource"]).is_some(),
                known,
                "{name}"
            );
        }
    }
}
