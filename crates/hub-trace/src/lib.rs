//! Code anchors for colocated jj/Git worktrees and deterministic session cards.

use hub_schema::{AgentTraceEdge, HubError};
use hub_store::HotIndex;

pub struct SessionCard {
    pub session_id: String,
    pub summary: String,
}

pub trait TraceIndex {
    fn record(&self, edge: &AgentTraceEdge) -> Result<(), HubError>;
    fn session_card(&self, session_id: &str, spans: &dyn HotIndex)
    -> Result<SessionCard, HubError>;
}
