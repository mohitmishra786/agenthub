use serde_json::Value;
pub fn extract(v: &Value) -> (String, &Value) {
    (
        super::session(v),
        v.pointer("/message/usage").unwrap_or(&v["usage"]),
    )
}

pub fn parent_session(path: &std::path::Path) -> Option<String> {
    let dir = path.parent()?;
    (dir.file_name()? == "subagents").then_some(())?;
    Some(hub_redact::clean(dir.parent()?.file_name()?.to_str()?))
}
