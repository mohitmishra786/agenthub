//! Loopback HTTP OTLP and incremental vendor logs. Redact before dispatch.

use hub_adapters::LogAdapter;
use hub_redact::{Redactor, Scrubbed};
use hub_schema::HubError;
use hub_store::HotIndex;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use tokio::sync::mpsc::Sender;

pub const OTLP_ADDR: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 4318);

/// Bounded channel for scrubbed OTLP payloads. No listener is started yet.
pub struct OtlpReceiver<R: Redactor> {
    pub redactor: R,
    pub output: Sender<Scrubbed>,
}

pub trait LogTailer {
    /// Return the next byte offset after indexing complete, scrubbed records.
    fn tail(
        &self,
        path: &Path,
        offset: u64,
        adapter: &dyn LogAdapter,
        redactor: &dyn Redactor,
        index: &dyn HotIndex,
    ) -> Result<u64, HubError>;
}
