//! Ingest on loopback. Acknowledge only after durable storage.
use anyhow::{Result, ensure};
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
mod history;
pub mod tail;
pub const OTLP_ADDR: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 4318);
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
fn usage(v: &Value, stats: &mut (i64, i64)) {
    match v {
        Value::Object(m) => {
            if let Some(key) = v["key"].as_str() {
                let n = &v["value"]["intValue"];
                let n = n
                    .as_i64()
                    .or_else(|| n.as_str()?.parse().ok())
                    .unwrap_or(0)
                    .max(0);
                match key {
                    "gen_ai.usage.input_tokens" | "gen_ai.usage.prompt_tokens" => {
                        stats.0 = stats.0.saturating_add(n)
                    }
                    "gen_ai.usage.output_tokens" | "gen_ai.usage.completion_tokens" => {
                        stats.1 = stats.1.saturating_add(n)
                    }
                    _ => {}
                }
            }
            for item in m.values() {
                usage(item, stats)
            }
        }
        Value::Array(a) => {
            for item in a {
                usage(item, stats)
            }
        }
        _ => {}
    }
}
fn persist(store: &Store, b: &Batch) -> StatusCode {
    let Ok(v) = decode(&b.signal, &b.body, b.proto) else {
        return StatusCode::BAD_REQUEST;
    };
    let mut stats = (0, 0);
    usage(&v, &mut stats);
    let body = scrub(&v.to_string());
    let source = format!("otlp/{}", b.signal);
    let result = store.checkpoint(&source).and_then(|off| {
        store.append(Record {
            source: &source,
            offset: off + 1,
            origin: &source,
            session: "otlp",
            tokens_in: stats.0,
            tokens_out: stats.1,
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
pub async fn serve(cfg: Config, dry: bool) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(OTLP_ADDR).await?;
    let app = router(Store::open(&cfg.home)?);
    // Exiting waits for blocking tasks, so a scan has to notice the shutdown.
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    tokio::spawn(async move {
        let cfg = Arc::new(cfg);
        let mut backlog = true;
        let mut trained = std::time::Instant::now();
        while !stopped.load(Ordering::Acquire) {
            let (c, s) = (cfg.clone(), stopped.clone());
            let caught_up = match tokio::task::spawn_blocking(move || {
                tail::pass(&c, dry, Some(SLICE), Some(&s))
            })
            .await
            {
                Ok(Ok(done)) => done,
                _ => {
                    eprintln!("log scan failed");
                    true
                }
            };
            if caught_up {
                if !dry
                    && (backlog || trained.elapsed() >= Duration::from_secs(300))
                    && !stopped.load(Ordering::Acquire)
                {
                    let c = cfg.clone();
                    let _ = tokio::task::spawn_blocking(move || tail::finish_backfill(&c)).await;
                    trained = std::time::Instant::now();
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            backlog = !caught_up;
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
}
