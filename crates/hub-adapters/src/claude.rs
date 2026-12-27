use serde_json::Value;
pub fn extract(v: &Value) -> (String, &Value) {
    (
        super::session(v),
        v.pointer("/message/usage").unwrap_or(&v["usage"]),
    )
}
