use serde_json::Value;
pub fn extract(v: &Value) -> (String, &Value) {
    let p = &v["payload"];
    let id = if v["type"] == "session_meta" {
        p["id"].as_str().unwrap_or_default().into()
    } else {
        super::session(p)
    };
    (
        id,
        p.pointer("/info/last_token_usage")
            .or_else(|| p.get("usage"))
            .unwrap_or(&v["usage"]),
    )
}
