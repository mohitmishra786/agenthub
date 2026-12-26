//! Escalate from the cheapest viable tier to a browser only when needed.

use crate::Page;
use hub_schema::HubError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Search,
    Fetch,
    Moli,
    MoliLayout,
    Chrome,
}

pub trait Router {
    fn resolve(&self, url: &str) -> Result<(Tier, Page), HubError>;
}
