//! Five web/UI tiers. Browser output must cross the redaction boundary.

use hub_redact::Scrubbed;
use hub_schema::HubError;

pub mod a11y;
pub mod chrome;
pub mod fetch;
pub mod moli;
pub mod search;
pub mod waterfall;

pub struct Page {
    pub content: Scrubbed,
}

pub trait Browser {
    fn navigate(&self, url: &str) -> Result<Page, HubError>;
}
