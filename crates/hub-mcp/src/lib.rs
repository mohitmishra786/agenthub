//! Stdio tool server. Keep stdout exclusive to MCP framing.
use anyhow::{Context, Result};
use hub_acp::relay::{Call, Service};
use hub_hook::Scope;
use hub_schema::Config;
use hub_store::{Scope as Search, Store};
use rmcp::{RoleServer, ServerHandler, ServiceExt, model::*, service::RequestContext};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};
pub const MEMORY_TOOLS: [&str; 5] = [
    "trace_for_files",
    "search_sessions",
    "read_blob",
    "capsule_read",
    "capsule_write",
];
pub const WEB_TOOLS: [&str; 5] = [
    "web_search",
    "web_fetch",
    "ui_inspect",
    "ui_act",
    "ui_screenshot",
];
pub struct Server {
    cfg: Config,
    engine: hub_web::waterfall::Engine,
    /// Folder that the agent works in.
    root: PathBuf,
}
pub fn tools() -> Vec<Tool> {
    let string = json!({"type":"string"});
    let integer = json!({"type":"integer"});
    [
        ("trace_for_files","Find sessions by path and optional line range",json!({"files":{"type":"array","items":string},"repo":string,"start":integer,"end":integer,"rev":string}),"files"),
        ("search_sessions","Search archived sessions",json!({"query":string,"origin":{"enum":hub_store::ORIGINS},"project":{"type":"string","description":"Folder"},"limit":{"type":"integer","maximum":100}}),"query"),
        ("read_blob","Read scrubbed evidence",json!({"id":string}),"id"),
        ("capsule_read","Read a handoff by ID, or compile one from a session, the latest of a harness, or the latest here",json!({"id":string,"session":string,"last":string,"full":{"type":"boolean","description":"With the whole diff"}}),""),
        ("capsule_write","Save a handoff. Without capsule it is compiled from a session and also written to a file",json!({"capsule":{"type":"object"},"session":string,"last":string,"goal":string}),""),
        ("delegate","Run a sequential child from a capsule",json!({"harness":string,"mode":{"enum":["implement","review","test","sequential"]},"capsule_id":string,"clone":{"type":"boolean"},"sandbox":{"type":"string","minLength":1},"profile":string,"max_budget_usd":{"type":"number"}}),"harness"),
        ("web_search","Search the web",json!({"query":string}),"query"),
        ("web_fetch","Fetch readable text",json!({"url":string}),"url"),
        ("ui_inspect","Get interactive @e refs",json!({"url":string,"layout":{"type":"boolean"},"reason":string}),"url"),
        ("ui_act","Batch actions on refs",json!({"actions":{"type":"array","items":{"type":"object","properties":{"op":{"enum":["click","focus","hover","fill","drag"]},"ref":string,"value":string},"required":["op","ref"]}}}),"actions"),
        ("ui_screenshot","Capture a masked PNG",json!({"url":string,"width":integer,"height":integer}),""),
    ].into_iter().map(|(n,d,p,r)|Tool::new(n,d,Arc::new(json!({"type":"object","properties":p,"required":if n=="delegate"{vec!["harness","mode","capsule_id"]}else if r.is_empty(){vec![]}else{vec![r]}}).as_object().unwrap().clone()))).collect()
}
pub fn memory(cfg: &Config, root: &Path, name: &str, v: &Value) -> Result<Value> {
    let db = Store::open(&cfg.home)?;
    let str_arg = |key: &str| v[key].as_str().context("missing string argument");
    Ok(match name {
        "trace_for_files" => {
            let root = root.to_str().context("the working folder is not UTF-8")?;
            let mut edges = vec![];
            for path in v["files"]
                .as_array()
                .context("files required")?
                .iter()
                .take(32)
            {
                edges.extend(hub_trace::lookup(
                    &db,
                    v["repo"].as_str().unwrap_or(root),
                    path.as_str().context("path required")?,
                    v["start"].as_u64().unwrap_or(1).try_into()?,
                    v["end"].as_u64().unwrap_or(u32::MAX as u64).try_into()?,
                    v["rev"].as_str(),
                )?)
            }
            json!(edges)
        }
        "search_sessions" => {
            let text = |key: &str| match &v[key] {
                Value::Null => Ok(None),
                other => other
                    .as_str()
                    .map(Some)
                    .with_context(|| format!("{key} must be text")),
            };
            // The identifier of a repository also works, as in `trace_for_files`.
            let project = text("project")?.map(|p| {
                let id = p.len() == 16 && p.bytes().all(|b| b.is_ascii_hexdigit());
                if id && !root.join(p).exists() {
                    p.to_owned()
                } else {
                    hub_trace::repo(&root.join(p))
                }
            });
            let limit = match &v["limit"] {
                Value::Null => 20,
                n => n.as_u64().context("limit must be a positive number")?,
            };
            json!(db.search_in(
                str_arg("query")?,
                &Search {
                    origin: text("origin")?,
                    project: project.as_deref(),
                    limit: limit.min(100) as usize,
                }
            )?)
        }
        "read_blob" => {
            let id = db.evidence(str_arg("id")?)?;
            json!(String::from_utf8(db.get(&id)?)?)
        }
        "capsule_read" if v["id"].is_null() => {
            let (p, slow) = compiled(cfg, &db, root, v)?;
            let place = "call this tool again with `full` set to true";
            let mut answer = json!({"packet":p.text.replace(hub_handoff::PLACE, place)});
            if v["full"] == true {
                answer["vcs_diff"] = json!(p.diff);
            }
            if slow {
                answer["note"] = json!("This session was read from the archive first");
            }
            answer
        }
        "capsule_read" => {
            let mut c = json!(hub_capsule::read(&db, str_arg("id")?)?);
            // The packet has the parts that matter of the rest.
            if c["packet"].is_string() && v["full"] != true {
                c = json!({"packet":c["packet"],"goal":c["goal"]});
            }
            c
        }
        "capsule_write" if v["capsule"].is_null() => {
            let (p, _) = compiled(cfg, &db, root, v)?;
            let saved = hub_handoff::save_file(cfg, &p)?;
            json!({"id":hub_handoff::save_capsule(&db, &p, false)?,"path":saved.path,"diff":saved.diff})
        }
        "capsule_write" => {
            json!({"id":hub_capsule::save(&db,v["session"].as_str().unwrap_or("mcp"),&serde_json::from_value(v["capsule"].clone())?,false)?})
        }
        _ => anyhow::bail!("unknown tool"),
    })
}
/// Compiles the handoff that an agent asks for. It sees the repository of its own
/// project only.
fn compiled(
    cfg: &Config,
    db: &Store,
    root: &Path,
    v: &Value,
) -> Result<(hub_handoff::Packet, bool)> {
    let choice = hub_handoff::Choice {
        session: v["session"].as_str(),
        last: v["last"].as_str(),
    };
    let session = hub_handoff::find(db, root, choice)?;
    anyhow::ensure!(session.is_some(), "there is no session of this project yet");
    let mut request = hub_handoff::Request {
        session,
        goal: v["goal"].as_str(),
        root: root.into(),
        only_root: true,
    };
    hub_handoff::current(db, cfg, &mut request)
}
/// The browser and the search run outside the sandbox of the agent, and must not
/// give it a network that it does not have.
fn permitted(cfg: &Config, name: &str, v: &Value) -> Result<()> {
    // Without a URL, a tool looks at the page that is already open.
    let local = || v["url"].as_str().is_none_or(hub_web::fetch::loopback);
    let allowed = match cfg.reach.as_deref() {
        // Each address is checked before a connection to it.
        None | Some("allow" | hub_schema::egress::MODE) => true,
        Some("localhost") => name.starts_with("ui_") && local(),
        Some(_) => false,
    };
    anyhow::ensure!(
        allowed || !WEB_TOOLS.contains(&name),
        "this agent has no network access. Start it with --net allow to use {name}"
    );
    Ok(())
}
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("hub", env!("CARGO_PKG_VERSION")))
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        Ok(ListToolsResult {
            tools: tools(),
            ..Default::default()
        })
    }
    async fn call_tool(
        &self,
        req: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let v = Value::Object(req.arguments.unwrap_or_default());
        let result = if let Err(e) = permitted(&self.cfg, &req.name, &v) {
            Err(e)
        } else if req.name == "delegate" {
            hub_acp::delegate::request(&self.cfg, &v).await
        } else if WEB_TOOLS.contains(&req.name.as_ref()) {
            self.engine.call(&req.name, &v).await
        } else {
            memory(&self.cfg, &self.root, &req.name, &v)
        };
        Ok(match result {
            Ok(mut v) if req.name == "ui_screenshot" => {
                let png = v["png"].take();
                let png = png.as_str().unwrap_or_default().to_string();
                let mut content = vec![ContentBlock::image(png, "image/png")];
                if v["re_rendered"] == true {
                    let text = json!({"re_rendered":true,"note":v["note"]});
                    content.push(ContentBlock::text(text.to_string()));
                }
                CallToolResult::success(content)
            }
            Ok(v) => CallToolResult::success(vec![ContentBlock::text(v.to_string())]),
            Err(e) => {
                let text = hub_redact::clean(&format!("{e:#}"));
                CallToolResult::error(vec![ContentBlock::text(text)])
            }
        }
        .into())
    }
}
/// Serves one client. The transport decides whether it is confined.
async fn session<T, E, A>(cfg: Config, root: PathBuf, transport: T) -> Result<()>
where
    T: rmcp::transport::IntoTransport<RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let engine = hub_web::waterfall::Engine::new(cfg.clone());
    let server = Server {
        cfg,
        engine: engine.clone(),
        root,
    };
    server.serve(transport).await?.waiting().await?;
    engine.shutdown().await
}
pub async fn serve(cfg: Config) -> Result<()> {
    session(cfg, std::env::current_dir()?, rmcp::transport::stdio()).await
}
/// Serves an agent through the relay of the process that started it.
pub fn relay(
    cfg: Config,
    call: Call,
    stream: UnixStream,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
    Box::pin(async move {
        match call.service {
            Service::Mcp => session(cfg, call.cwd, stream.into_split()).await,
            Service::Status => {
                let mut bytes = vec![];
                stream.take(1 << 20).read_to_end(&mut bytes).await?;
                tokio::task::spawn_blocking(move || {
                    hub_acp::sense::status(&cfg, &serde_json::from_slice(&bytes)?)
                })
                .await?
            }
            Service::Hook {
                event,
                gemini,
                all_projects,
            } => {
                let (input, mut output) = stream.into_split();
                let mut bytes = vec![];
                input.take(32 << 20).read_to_end(&mut bytes).await?;
                let answer = tokio::task::spawn_blocking(move || {
                    hook(&cfg, &event, gemini, all_projects, &bytes, &call.cwd)
                })
                .await?;
                let (status, text) = match answer {
                    Ok(text) => (0, text),
                    Err(e) => (1, hub_redact::clean(&format!("{e:#}"))),
                };
                output.write_u8(status).await?;
                output.write_all(text.as_bytes()).await?;
                Ok(())
            }
        }
    })
}
fn hook(
    cfg: &Config,
    event: &str,
    gemini: bool,
    all: bool,
    input: &[u8],
    root: &Path,
) -> Result<String> {
    let scope = if all { Scope::All } else { Scope::Project };
    let input = if input.trim_ascii().is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(input)?
    };
    let answer = if gemini {
        hub_hook::gemini(&cfg.home, event, &input, root, scope)?.to_string()
    } else {
        hub_hook::plain(&cfg.home, event, &input, root, scope)?
    };
    if let (Some(session), Some((mode, profile))) = (input["session_id"].as_str(), &cfg.account) {
        Store::open(&cfg.home)?.session_account(
            &hub_redact::identity(session),
            &cfg.harness,
            *mode,
            profile.as_deref(),
            true,
        )?;
    }
    Ok(answer)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn web_schema_budget() {
        assert_eq!(tools().len(), 11);
        let web: Vec<_> = tools()
            .into_iter()
            .filter(|t| WEB_TOOLS.contains(&t.name.as_ref()))
            .collect();
        assert_eq!(web.len(), 5);
        assert!(serde_json::to_vec(&web).unwrap().len() <= 2000);
    }
    #[test]
    fn tools_do_not_extend_the_network_of_an_agent() {
        let mut cfg = Config::default();
        let ok =
            |cfg: &Config, name: &str, url: &str| permitted(cfg, name, &json!({"url":url})).is_ok();
        assert!(ok(&cfg, "web_fetch", "https://example.org"));
        cfg.reach = Some("deny".into());
        for name in WEB_TOOLS {
            assert!(!ok(&cfg, name, "http://127.0.0.1/"), "{name}");
        }
        assert!(ok(&cfg, "capsule_read", ""));
        cfg.reach = Some("localhost".into());
        assert!(!ok(&cfg, "web_search", ""));
        assert!(ok(&cfg, "ui_inspect", "http://127.0.0.1:80/x"));
        assert!(ok(&cfg, "ui_inspect", "http://[::1]:80/x"));
        for url in [
            "http://localhost.example.org/",
            "http://localhost:1@example.org/",
            "file:///x",
        ] {
            assert!(!ok(&cfg, "ui_inspect", url), "{url}");
        }
    }
    #[test]
    fn round_trip() -> Result<()> {
        let t = tempfile::tempdir()?;
        let cfg = Config::open(t.path().into())?;
        let v = json!({"capsule":{"goal":"test","vcs_diff":"","last_test_error":null,"dead_ends":[],"blob_refs":[]}});
        let id = memory(&cfg, t.path(), "capsule_write", &v)?;
        assert_eq!(memory(&cfg, t.path(), "capsule_read", &id)?, v["capsule"]);
        Ok(())
    }
}
