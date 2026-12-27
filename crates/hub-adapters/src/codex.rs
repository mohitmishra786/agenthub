use serde_json::Value;
static NONE: Value = Value::Null;
pub fn extract(v: &Value) -> (String, &Value) {
    let p = &v["payload"];
    if v["type"] == "token_usage_record" {
        // Its session_id names the root thread of a subagent. The token_count
        // event of the same response already carries the usage.
        return (p["thread_id"].as_str().unwrap_or_default().into(), &NONE);
    }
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

/// Only a marker with an explicit turn ID can affect that turn.
pub fn turn(v: &Value) -> (Option<&str>, Option<&'static str>) {
    let p = &v["payload"];
    let kind = p["type"]
        .as_str()
        .or_else(|| v["type"].as_str())
        .unwrap_or_default();
    let id = p["turn_id"]
        .as_str()
        .or_else(|| v["turn_id"].as_str())
        .filter(|s| !s.is_empty());
    let status = p["status"].as_str().or_else(|| v["status"].as_str());
    let failed = matches!(kind, "error" | "task_failed" | "turn_failed" | "turn_error")
        || matches!(status, Some("failed" | "error"))
        || [&p["error"], &v["error"]]
            .iter()
            .any(|e| !e.is_null() && **e != false && **e != "");
    let state = if failed {
        "failed"
    } else {
        match kind {
            "task_started" | "turn_started" => "incomplete",
            "task_complete" | "turn_complete" if id.is_some() => "completed",
            "turn_aborted"
                if id.is_some()
                    && matches!(
                        p["reason"].as_str().or_else(|| v["reason"].as_str()),
                        Some(
                            "interrupted"
                                | "user_cancelled"
                                | "user_canceled"
                                | "cancelled"
                                | "canceled"
                                | "user_interrupt"
                                | "user"
                        )
                    ) =>
            {
                "aborted"
            }
            "turn_aborted" | "task_complete" | "turn_complete" => "unknown",
            _ => return (id, None),
        }
    };
    (id, Some(state))
}
