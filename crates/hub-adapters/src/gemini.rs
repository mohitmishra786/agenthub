use serde_json::Value;
pub fn extract(v: &Value) -> (String, &Value) {
    let id = super::session(v);
    let v = message(v);
    (
        if id.is_empty() { super::session(v) } else { id },
        v.get("usageMetadata")
            .or_else(|| v.get("tokens"))
            .unwrap_or(&v["usage"]),
    )
}

/// Session headers in JSONL carry the same session ID as the outer JSON document.
pub fn message(v: &Value) -> &Value {
    v.get("message").filter(|m| m.is_object()).unwrap_or(v)
}
pub fn identity(v: &Value) -> String {
    let m = message(v);
    if let Some(id) = m["id"]
        .as_str()
        .or_else(|| m["messageId"].as_str())
        .filter(|id| !id.is_empty())
    {
        return format!("id:{id}");
    }
    let mut normalized = m.clone();
    if let Some(fields) = normalized.as_object_mut() {
        for key in ["sessionId", "session_id", "sessionID", "projectHash"] {
            fields.remove(key);
        }
    }
    format!("body:{normalized}")
}
