//! Both ingest and browser egress must be scrubbed before storage or display.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    Ingest,
    BrowserEgress,
}

/// Only this crate can construct a scrubbed payload.
pub struct Scrubbed(Vec<u8>);

impl Scrubbed {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

pub trait Redactor {
    /// Return None to block the payload when safe redaction is unavailable.
    fn scrub(&self, boundary: Boundary, raw: &[u8]) -> Option<Scrubbed>;
}

pub struct StubRedactor;

impl Redactor for StubRedactor {
    fn scrub(&self, _: Boundary, _: &[u8]) -> Option<Scrubbed> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_blocks_both_boundaries() {
        for boundary in [Boundary::Ingest, Boundary::BrowserEgress] {
            assert!(StubRedactor.scrub(boundary, b"Cookie: secret").is_none());
        }
    }
}
