//! Vendor readers operate on scrubbed data. Unknown events remain archivable.
pub mod claude;
pub mod codex;
pub mod discovery;
pub mod gemini;
pub mod opencode;
pub mod pruner;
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
pub fn parse(h: HarnessKind, s: &Scrubbed) -> Usage {
    let Ok(v) = serde_json::from_slice::<Value>(s.as_bytes()) else {
        return Usage::default();
    };
    let (mut u, usage) = match h {
        HarnessKind::ClaudeCode => claude::extract(&v),
        HarnessKind::Codex => codex::extract(&v),
        HarnessKind::GeminiCli => gemini::extract(&v),
        HarnessKind::OpenCode => opencode::extract(&v),
    };
    if u.is_empty() {
        u = session(&v)
    }
    Usage {
        session: u,
        input: count(
            usage,
            &["input_tokens", "input", "promptTokenCount", "prompt_tokens"],
        ),
        output: count(
            usage,
            &[
                "output_tokens",
                "output",
                "candidatesTokenCount",
                "completion_tokens",
            ],
        ),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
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
