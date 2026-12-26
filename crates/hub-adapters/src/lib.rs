//! Isolate vendor log formats behind a shared parser contract.

use hub_schema::{HubError, TelemetrySpan};

pub mod claude;
pub mod codex;
pub mod gemini;
pub mod opencode;
pub mod pruner;

pub trait LogAdapter {
    fn parse(&self, scrubbed_record: &[u8]) -> Result<TelemetrySpan, HubError>;
}
