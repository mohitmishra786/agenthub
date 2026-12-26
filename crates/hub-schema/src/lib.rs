//! Shared data contracts. These types perform no I/O.

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HarnessKind {
    ClaudeCode,
    Codex,
    GeminiCli,
    OpenCode,
}

/// Normalized OpenTelemetry GenAI span, with an optional archived payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetrySpan {
    pub trace_id: String,
    pub parent_span_id: Option<String>,
    pub harness: HarnessKind,
    pub model: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub latency_ms: u64,
    pub blob_hash: Option<String>,
}

/// A session's link to a line range at a particular revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTraceEdge {
    pub repo_id: String,
    pub file_path: String,
    pub line_start: u32,
    pub line_end: u32,
    pub vcs_rev: String,
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffCapsule {
    pub goal: String,
    pub vcs_diff: String,
    pub last_test_error: Option<String>,
    pub dead_ends: Vec<String>,
    pub blob_refs: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Error)]
pub enum HubError {
    #[error("{0} is unavailable in this scaffold")]
    NotImplemented(&'static str),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_span_round_trips_without_parent_or_blob() {
        let span = TelemetrySpan {
            trace_id: "t1".into(),
            parent_span_id: None,
            harness: HarnessKind::Codex,
            model: "fixture".into(),
            tokens_in: 123,
            tokens_out: 45,
            latency_ms: 67,
            blob_hash: None,
        };
        let json = serde_json::to_string(&span).unwrap();
        assert_eq!(serde_json::from_str::<TelemetrySpan>(&json).unwrap(), span);
    }
}
