//! Compact interactive @e1..@eN references and batched action diffs.

use hub_redact::Scrubbed;
use hub_schema::HubError;

pub const INSPECT_TOKENS: std::ops::RangeInclusive<usize> = 800..=1_200;

pub struct ElementRef {
    pub id: String,
    pub role: String,
    pub name: Scrubbed,
}

pub trait Accessibility {
    fn inspect(&self) -> Result<Vec<ElementRef>, HubError>;
    fn act(&self, actions: &[(&str, &str)]) -> Result<Scrubbed, HubError>;
}
