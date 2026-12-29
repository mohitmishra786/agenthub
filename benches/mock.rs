//! Explicit, loopback-only browser double for validating harness mechanics.
use super::*;
use axum::{
    Router,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    routing::get,
};
use std::os::unix::fs::PermissionsExt;

pub fn configure(cfg: &mut Config, dir: &Path) -> Result<()> {
    let path = dir.join("browser");
    let binary = std::env::current_exe()?;
    std::fs::write(
        &path,
        format!(
            r#"#!/bin/sh
# Both the sandboxed help probe and the CDP server must be unable to open
# the hub database, even when the path is known.
if [ "{}" = true ] && ( : < '{}/state/state.db' ) 2>/dev/null; then exit 1; fi
block={}
while [ "$#" -gt 0 ]; do
    case "$1" in
        serve) moli=1 ;;
        --help) echo "  --host HOST"; echo "  --mock"; echo "  -l, --lazy"; if [ "$block" = true ]; then echo "  --block-host-file-access"; fi; exit 0 ;;
        --block-host-file-access) test "$block" = true || exit 1; protected=1 ;;
        --mock) dom=1 ;;
        --lazy) test "$dom" != 1 || exit 1 ;;
        --layout) exit 1 ;;
        --host) shift; test "$1" = 127.0.0.1 || exit 1; bound=1 ;;
        --remote-debugging-address=127.0.0.1) bound=1 ;;
        --remote-debugging-port=*) port="${{1#*=}}" ;;
        --port) shift; port="$1" ;;
    esac
    shift
done
if [ "$moli" = 1 ] && [ "$block" = true ]; then test "$protected" = 1 || exit 1; fi
test "$bound" = 1 && test "$port" != 9222 || exit 1
# Like Moli, refuse screenshots without layout.
if [ "$dom" = 1 ]; then AGENTHUB_MOCK_DOM=1; export AGENTHUB_MOCK_DOM; fi
exec '{}' bench --mock-cdp "$port"
"#,
            cfg!(target_os = "macos"),
            dir.display().to_string().replace('\'', "'\\''"),
            std::env::var_os("AGENTHUB_MOCK_MOLI_BLOCK").is_some(),
            binary.display().to_string().replace('\'', "'\\''")
        ),
    )?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
    for name in ["moli", "chrome-headless-shell"] {
        cfg.browsers.insert(name.into(), path.clone());
    }
    cfg.home = dir.join("state");
    cfg.mock_browser = true;
    cfg.moli_idle = 1;
    cfg.chrome_idle = 1;
    Ok(())
}
pub async fn serve(port: u16) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let app = Router::new()
        .route(
            "/json/version",
            get(move || async move {
                axum::Json(json!({"webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/cdp")}))
            }),
        )
        .route(
            "/cdp",
            get(|upgrade: WebSocketUpgrade| async move { upgrade.on_upgrade(handle) }),
        );
    axum::serve(listener, app).await?;
    Ok(())
}
async fn handle(mut ws: WebSocket) {
    let mut location = "about:blank".to_string();
    let mut bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut bytes, 2, 2);
        enc.set_color(png::ColorType::Rgb);
        let Ok(mut writer) = enc.write_header() else {
            return;
        };
        if writer.write_image_data(&[42; 12]).is_err() {
            return;
        }
    }
    while let Some(Ok(Message::Text(msg))) = ws.recv().await {
        let Ok(v) = serde_json::from_str::<Value>(&msg) else {
            break;
        };
        let p = &v["params"];
        if v["method"] == "Page.captureScreenshot"
            && std::env::var_os("AGENTHUB_MOCK_DOM").is_some()
        {
            let refusal = json!({"id":v["id"],"error":{"code":-32000,"message":"no layout"}});
            if ws
                .send(Message::Text(refusal.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
            continue;
        }
        let result = match v["method"].as_str().unwrap_or_default() {
            "Browser.getVersion" => {
                json!({"protocolVersion":"1.3","product":"Chrome/120.0","revision":"fixture","userAgent":"fixture","jsVersion":"1"})
            }
            "Target.getTargets" => json!({"targetInfos":[]}),
            "Target.getBrowserContexts" => json!({"browserContextIds":[]}),
            "Target.createBrowserContext" => json!({"browserContextId":"mock"}),
            "Target.createTarget" => json!({"targetId":"target"}),
            "Target.attachToTarget" => json!({"sessionId":"t"}),
            "Page.navigate" => {
                location = p["url"].as_str().unwrap_or_default().to_string();
                json!({"frameId":"1"})
            }
            "Page.captureScreenshot" => json!({"data":STANDARD.encode(&bytes)}),
            "Runtime.evaluate" => {
                let expr = p["expression"].as_str().unwrap_or_default();
                let value = if expr == "location.href" {
                    json!(location)
                } else if expr.contains("const refs =") {
                    json!(["@e1 button Open"])
                } else if expr.contains("doc.outerHTML") {
                    json!("<button>Open</button>")
                } else if expr.contains("window.hubCases") {
                    json!([true, true, true, true, true, true])
                } else {
                    json!(true)
                };
                json!({"result":{"value":value}})
            }
            _ => json!({}),
        };
        if ws
            .send(Message::Text(
                json!({"id":v["id"],"result":result}).to_string().into(),
            ))
            .await
            .is_err()
        {
            break;
        }
    }
}
