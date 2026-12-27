use serde_json::Value;
pub fn extract(v: &Value) -> (String, &Value) {
    (
        super::session(v),
        v.get("usageMetadata")
            .or_else(|| v.get("tokens"))
            .unwrap_or(&v["usage"]),
    )
}
