//! Tier 1 will extract hydration JSON or use dom_smoothie and html-to-markdown.

use crate::Page;
use hub_schema::HubError;

pub trait Fetch {
    fn fetch(&self, url: &str) -> Result<Page, HubError>;
}

pub struct WreqFetch;

impl Fetch for WreqFetch {
    fn fetch(&self, _: &str) -> Result<Page, HubError> {
        Err(HubError::NotImplemented("wreq"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_is_offline() {
        assert!(matches!(
            WreqFetch.fetch("https://example.invalid"),
            Err(HubError::NotImplemented("wreq"))
        ));
    }
}
