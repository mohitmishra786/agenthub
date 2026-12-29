//! Vendor readers operate on scrubbed data. Unknown events remain archivable.
pub mod claude;
pub mod codex;
pub mod discovery;
pub mod events;
pub mod gemini;
pub mod opencode;
pub mod pruner;
pub mod shell;
pub mod shorten;
pub mod signals;
pub mod snapshot;
use hub_redact::Scrubbed;
use hub_schema::HarnessKind;
use serde_json::Value;
#[derive(Default, Debug, PartialEq)]
pub struct Usage {
    pub session: String,
    pub input: i64,
    pub output: i64,
}
fn count(v: &Value, names: &[&str]) -> i64 {
    names
        .iter()
        .find_map(|k| v[*k].as_i64())
        .unwrap_or(0)
        .max(0)
}
fn session(v: &Value) -> String {
    [
        "sessionId",
        "session_id",
        "sessionID",
        "conversation_id",
        "thread_id",
    ]
    .iter()
    .find_map(|k| v[*k].as_str())
    .unwrap_or_default()
    .to_owned()
}
fn extract(h: HarnessKind, v: &Value) -> (String, &Value) {
    let (mut id, usage) = match h {
        HarnessKind::ClaudeCode => claude::extract(v),
        HarnessKind::Codex => codex::extract(v),
        HarnessKind::GeminiCli => gemini::extract(v),
        HarnessKind::OpenCode => opencode::extract(v),
    };
    if id.is_empty() {
        id = session(v)
    }
    (id, usage)
}
/// The session that a row names, or an empty string.
pub fn session_of(h: HarnessKind, row: &Value) -> String {
    extract(h, row).0
}
pub fn parse(h: HarnessKind, s: &Scrubbed) -> Usage {
    let Ok(v) = serde_json::from_slice::<Value>(s.as_bytes()) else {
        return Usage::default();
    };
    let (u, usage) = extract(h, &v);
    // Codex and Gemini include cached input. Claude and OpenCode report it apart.
    let (cached, reasoning) = match h {
        HarnessKind::ClaudeCode => (
            count(usage, &["cache_read_input_tokens"])
                .saturating_add(count(usage, &["cache_creation_input_tokens"])),
            0,
        ),
        HarnessKind::OpenCode => (
            count(&usage["cache"], &["read"]).saturating_add(count(&usage["cache"], &["write"])),
            count(usage, &["reasoning"]),
        ),
        _ => (0, 0),
    };
    Usage {
        session: u,
        input: count(
            usage,
            &["input_tokens", "input", "promptTokenCount", "prompt_tokens"],
        )
        .saturating_add(cached),
        output: count(
            usage,
            &[
                "output_tokens",
                "output",
                "candidatesTokenCount",
                "completion_tokens",
            ],
        )
        .saturating_add(reasoning),
    }
}
/// Name the response that a row's usage belongs to. Claude repeats usage on every
/// content block of a message, and Codex re-emits unchanged totals. Pass the row
/// before redaction, which masks message IDs, and store only a hash.
pub fn usage_key(h: HarnessKind, raw: &Value, session: &str) -> Option<String> {
    match h {
        HarnessKind::ClaudeCode => {
            let message = &raw["message"];
            message.get("usage")?;
            let id = message["id"].as_str().filter(|id| !id.is_empty())?;
            Some(format!("claude:{id}"))
        }
        HarnessKind::Codex => {
            let total = raw.pointer("/payload/info/total_token_usage")?;
            Some(format!("codex:{session}:{total}"))
        }
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cached_input_and_reasoning_are_counted() {
        for (h, row, expected) in [
            (
                HarnessKind::ClaudeCode,
                r#"{"message":{"usage":{"input_tokens":2,"cache_read_input_tokens":100,"cache_creation_input_tokens":30,"output_tokens":3}}}"#,
                (132, 3),
            ),
            (
                HarnessKind::Codex,
                r#"{"payload":{"info":{"last_token_usage":{"input_tokens":50,"cached_input_tokens":40,"output_tokens":9,"reasoning_output_tokens":5}}}}"#,
                (50, 9),
            ),
            (
                HarnessKind::Codex,
                r#"{"type":"token_usage_record","payload":{"session_id":"root","thread_id":"child","usage":{"input_tokens":50,"output_tokens":9}}}"#,
                (0, 0),
            ),
            (
                HarnessKind::OpenCode,
                r#"{"tokens":{"input":2,"output":3,"reasoning":4,"cache":{"read":10,"write":1}}}"#,
                (13, 7),
            ),
        ] {
            let u = parse(h, &hub_redact::scrub(row));
            assert_eq!((u.input, u.output), expected, "{row}");
            assert_ne!(u.session, "root");
        }
    }
    #[test]
    fn four_formats() {
        for (h, row) in [
            (
                HarnessKind::ClaudeCode,
                r#"{"message":{"usage":{"input_tokens":2,"output_tokens":3}}}"#,
            ),
            (
                HarnessKind::Codex,
                r#"{"payload":{"info":{"last_token_usage":{"input_tokens":2,"output_tokens":3}}}}"#,
            ),
            (
                HarnessKind::GeminiCli,
                r#"{"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3}}"#,
            ),
            (
                HarnessKind::OpenCode,
                r#"{"tokens":{"input":2,"output":3}}"#,
            ),
        ] {
            let u = parse(h, &hub_redact::scrub(row));
            assert_eq!((u.input, u.output), (2, 3));
        }
    }
}
