use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use hub_schema::Config;
use hub_web::{
    fetch::{HttpFetcher, Rustls},
    moli::Cdp,
    waterfall::Engine,
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_tungstenite::{accept_async, tungstenite::Message};

async fn http(response: String) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0; 2048];
        socket.read_exact(&mut buf[..4]).await.unwrap();
        let _ = socket.read(&mut buf).await;
        socket.write_all(response.as_bytes()).await.unwrap();
    });
    Ok(format!("http://{addr}"))
}
#[tokio::test]
async fn redirected_metadata_is_blocked() -> Result<()> {
    let url=http("HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/\r\nContent-Length: 0\r\n\r\n".into()).await?;
    let err = Rustls.fetch(&Config::default(), &url).await.unwrap_err();
    assert!(err.to_string().contains("blocked"));
    Ok(())
}
#[tokio::test]
async fn static_and_cached() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let engine = Engine::new(Config::open(tmp.path().into())?);
    let body = "<html><body><h1>Daily notes</h1><p>password=secret</p></body></html>";
    let url = http(format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ))
    .await?;
    let v = json!({"url":url});
    let first = engine.call("web_fetch", &v).await?;
    assert!(first.to_string().contains("Daily notes"));
    assert!(!first.to_string().contains("secret"));
    assert_eq!(engine.call("web_fetch", &v).await?["tier"], "cache");
    Ok(())
}
#[tokio::test]
async fn cdp_interception_and_masking() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let task = tokio::spawn(async move {
        let mut ws = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let mut masked = false;
        let mut denied = false;
        while let Some(Ok(msg)) = ws.next().await {
            let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            let result = match v["method"].as_str().unwrap() {
                "Target.createBrowserContext" => json!({"browserContextId":"ctx"}),
                "Target.createTarget" => json!({"targetId":"t"}),
                "Target.attachToTarget" => json!({"sessionId":"s"}),
                "Page.navigate" => {
                    let event = json!({"method":"Fetch.requestPaused","sessionId":"s","params":{"requestId":"req","request":{"url":"http://169.254.0.1"}}});
                    ws.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                    json!({})
                }
                "Fetch.failRequest" => {
                    denied = true;
                    json!({})
                }
                "Runtime.evaluate" => {
                    let expr = v["params"]["expression"].as_str().unwrap();
                    if expr.contains("createElement('style')") {
                        masked = true;
                    }
                    let value = if expr == "location.href" {
                        json!("http://localhost/")
                    } else {
                        json!(true)
                    };
                    json!({"result":{"value":value}})
                }
                "Page.captureScreenshot" => {
                    assert!(masked && denied);
                    json!({"data":"png"})
                }
                _ => json!({}),
            };
            ws.send(Message::Text(
                json!({"id":v["id"],"result":result}).to_string().into(),
            ))
            .await
            .unwrap()
        }
    });
    let mut cdp = Cdp::connect(Arc::new(Config::default()), &format!("ws://{addr}")).await?;
    assert_eq!(cdp.open(&"http://localhost/".parse()?).await?, "ctx");
    // The page went elsewhere while it loaded. Now it claims a loopback address,
    // which a reload must not use.
    let address = "http://localhost/".parse()?;
    assert!(cdp.page(None).await.is_err());
    assert!(
        cdp.page(Some(&"http://localhost/other".parse()?))
            .await
            .is_err()
    );
    // Its own address is fine. A frame from elsewhere is enough to get here.
    assert_eq!(cdp.page(Some(&address)).await?, address);
    assert_eq!(cdp.capture().await?, "png");
    drop(cdp);
    task.await?;
    Ok(())
}

#[tokio::test]
async fn cached_egress_keeps_query_secrets_masked() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let cfg = Config::open(tmp.path().into())?;
    let db = hub_store::Store::open(tmp.path())?;
    // Even a structured string returned from the cache goes through the egress filter.
    let url = "http://127.0.0.1/";
    let body = hub_redact::scrub("https://site.invalid/?key=privatevalue");
    db.cache(&format!("url:{url}"), &body, 30)?;
    let result = Engine::new(cfg)
        .call("web_fetch", &json!({"url":url}))
        .await?;
    assert_eq!(result["tier"], "cache");
    assert!(!result.to_string().contains("privatevalue"));
    Ok(())
}
