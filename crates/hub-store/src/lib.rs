//! Contracts for the local hot index, cold archive and URL cache.

use hub_schema::{HubError, TelemetrySpan};
use std::time::SystemTime;

pub trait HotIndex {
    fn insert(&self, span: &TelemetrySpan) -> Result<(), HubError>;
    fn search(&self, query: &str) -> Result<Vec<TelemetrySpan>, HubError>;
}

/// Future state.db backend with WAL and FTS5.
pub struct SqliteIndex;

impl HotIndex for SqliteIndex {
    fn insert(&self, _: &TelemetrySpan) -> Result<(), HubError> {
        Err(HubError::NotImplemented("SQLite WAL"))
    }

    fn search(&self, _: &str) -> Result<Vec<TelemetrySpan>, HubError> {
        Err(HubError::NotImplemented("SQLite FTS5"))
    }
}

/// Address blobs by the BLAKE3 hash of the uncompressed, scrubbed content.
pub trait BlobStore {
    fn put(&self, bytes: &[u8]) -> Result<String, HubError>;
    fn get(&self, hash: &str) -> Result<Vec<u8>, HubError>;
}

/// Future Zstd archive under blobs/.
pub struct ZstdCas;

impl BlobStore for ZstdCas {
    fn put(&self, _: &[u8]) -> Result<String, HubError> {
        Err(HubError::NotImplemented("Zstd CAS"))
    }

    fn get(&self, _: &str) -> Result<Vec<u8>, HubError> {
        Err(HubError::NotImplemented("Zstd CAS"))
    }
}

pub struct CachedUrl {
    pub url: String,
    pub blob_hash: String,
    pub expires_at: SystemTime,
}

pub trait UrlCache {
    fn lookup(&self, url: &str, now: SystemTime) -> Result<Option<CachedUrl>, HubError>;
    fn store(&self, entry: &CachedUrl) -> Result<(), HubError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use hub_schema::HarnessKind;

    #[test]
    fn sqlite_stub_neither_acknowledges_writes_nor_reports_empty_results() {
        let span = TelemetrySpan {
            trace_id: "trace".into(),
            parent_span_id: None,
            harness: HarnessKind::ClaudeCode,
            model: "fixture".into(),
            tokens_in: 1,
            tokens_out: 2,
            latency_ms: 3,
            blob_hash: None,
        };
        assert_eq!(
            SqliteIndex.insert(&span),
            Err(HubError::NotImplemented("SQLite WAL"))
        );
        assert_eq!(
            SqliteIndex.search("trace"),
            Err(HubError::NotImplemented("SQLite FTS5"))
        );
    }

    #[test]
    fn cas_stub_cannot_claim_a_successful_archive_or_read() {
        assert_eq!(
            ZstdCas.put(b"fixture"),
            Err(HubError::NotImplemented("Zstd CAS"))
        );
        assert_eq!(
            ZstdCas.get("missing"),
            Err(HubError::NotImplemented("Zstd CAS"))
        );
    }
}
