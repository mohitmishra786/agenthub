//! Lifecycle hooks. SessionStart targets less than 5 ms for the local TOC.

use hub_schema::HubError;
use hub_store::HotIndex;
use hub_trace::SessionCard;

pub const TOC_TOKENS: usize = 300;

pub trait LifecycleHooks {
    fn session_start(&self, cards: &[SessionCard]) -> Result<String, HubError>;
    fn post_tool_use(&self, session_id: &str, index: &dyn HotIndex) -> Result<(), HubError>;
    fn session_end(&self, session_id: &str) -> Result<(), HubError>;
}
