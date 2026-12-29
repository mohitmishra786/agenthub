//! Stdio tool server. Keep stdout exclusive to MCP framing.
use anyhow::{Context, Result};
use hub_schema::Config;
use hub_store::Store;
use rmcp::{RoleServer, ServerHandler, ServiceExt, model::*, service::RequestContext};
use serde_json::{Value, json};
use std::sync::Arc;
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
pub struct Server(pub Config, hub_web::waterfall::Engine);
pub fn tools() -> Vec<Tool> {
    let string = json!({"type":"string"});
    let integer = json!({"type":"integer"});
    [
        ("trace_for_files","Find sessions by path and optional line range",json!({"files":{"type":"array","items":string},"repo":string,"start":integer,"end":integer,"rev":string}),"files"),
        ("search_sessions","Search archived sessions",json!({"query":string}),"query"),
        ("read_blob","Read scrubbed evidence",json!({"id":string}),"id"),
        ("capsule_read","Read a handoff",json!({"id":string}),"id"),
        ("capsule_write","Save a handoff",json!({"capsule":{"type":"object"},"session":string}),"capsule"),
        ("delegate","Run a sequential child from a capsule",json!({"harness":string,"mode":{"enum":["implement","review","test","sequential"]},"capsule_id":string,"clone":{"type":"boolean"},"sandbox":{"type":"string","minLength":1}}),"harness"),
        ("web_search","Search the web",json!({"query":string}),"query"),
        ("web_fetch","Fetch readable text",json!({"url":string}),"url"),
        ("ui_inspect","Get interactive @e refs",json!({"url":string,"layout":{"type":"boolean"},"reason":string}),"url"),
        ("ui_act","Batch actions on refs",json!({"actions":{"type":"array","items":{"type":"object","properties":{"op":{"enum":["click","focus","hover","fill","drag"]},"ref":string,"value":string},"required":["op","ref"]}}}),"actions"),
        ("ui_screenshot","Capture a masked PNG",json!({"url":string,"width":integer,"height":integer}),""),
    ].into_iter().map(|(n,d,p,r)|Tool::new(n,d,Arc::new(json!({"type":"object","properties":p,"required":if n=="delegate"{vec!["harness","mode","capsule_id"]}else if r.is_empty(){vec![]}else{vec![r]}}).as_object().unwrap().clone()))).collect()
}
pub fn memory(cfg: &Config, name: &str, v: &Value) -> Result<Value> {
    let db = Store::open(&cfg.home)?;
    let str_arg = |key: &str| v[key].as_str().context("missing string argument");
    Ok(match name {
        "trace_for_files" => {
            let repo = hub_trace::repo(&std::env::current_dir()?);
            let mut edges = vec![];
            for path in v["files"]
                .as_array()
                .context("files required")?
                .iter()
                .take(32)
            {
                edges.extend(hub_trace::lookup(
                    &db,
                    v["repo"].as_str().unwrap_or(&repo),
                    path.as_str().context("path required")?,
                    v["start"].as_u64().unwrap_or(1).try_into()?,
                    v["end"].as_u64().unwrap_or(u32::MAX as u64).try_into()?,
                    v["rev"].as_str(),
                )?)
            }
            json!(edges)
        }
        "search_sessions" => json!(db.search(str_arg("query")?, 20)?),
        "read_blob" => json!(String::from_utf8(db.get(str_arg("id")?)?)?),
        "capsule_read" => json!(hub_capsule::read(&db, str_arg("id")?)?),
        "capsule_write" => {
            json!({"id":hub_capsule::save(&db,v["session"].as_str().unwrap_or("mcp"),&serde_json::from_value(v["capsule"].clone())?,false)?})
        }
        _ => anyhow::bail!("unknown tool"),
    })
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
        let result = if req.name == "delegate" {
            hub_acp::delegate::request(&self.0, &v).await
        } else if WEB_TOOLS.contains(&req.name.as_ref()) {
            self.1.call(&req.name, &v).await
        } else {
            memory(&self.0, &req.name, &v)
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
                CallToolResult::error(vec![ContentBlock::text(hub_redact::clean(&e.to_string()))])
            }
        }
        .into())
    }
}
pub async fn serve(cfg: Config) -> Result<()> {
    let engine = hub_web::waterfall::Engine::new(cfg.clone());
    Server(cfg, engine.clone())
        .serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await?;
    engine.shutdown().await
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
    fn round_trip() -> Result<()> {
        let t = tempfile::tempdir()?;
        let cfg = Config::open(t.path().into())?;
        let v = json!({"capsule":{"goal":"test","vcs_diff":"","last_test_error":null,"dead_ends":[],"blob_refs":[]}});
        let id = memory(&cfg, "capsule_write", &v)?;
        assert_eq!(memory(&cfg, "capsule_read", &id)?, v["capsule"]);
        Ok(())
    }
}
