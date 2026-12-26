//! Stdio MCP server contracts for memory, handoff and bounded web/UI tools.

use hub_capsule::CapsuleBuilder;
use hub_schema::HubError;
use hub_store::BlobStore;
use hub_trace::TraceIndex;
use hub_web::waterfall::Router;

pub const WEB_SCHEMA_TOKENS: usize = 550;
pub const WEB_TOOLS: [&str; 5] = [
    "web_search",
    "web_fetch",
    "ui_inspect",
    "ui_act",
    "ui_screenshot",
];
pub const MEMORY_TOOLS: [&str; 5] = [
    "trace_for_files",
    "search_sessions",
    "read_blob",
    "capsule_read",
    "capsule_write",
];

pub trait StdioServer {
    fn serve(
        &self,
        archive: &dyn BlobStore,
        traces: &dyn TraceIndex,
        capsules: &dyn CapsuleBuilder,
        web: &dyn Router,
    ) -> Result<(), HubError>;
}
