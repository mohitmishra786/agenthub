//! Tier 0 checks the URL TTL cache before Exa, Parallel, Brave, Linkup or /llms.txt.

use hub_schema::HubError;
use hub_store::UrlCache;

pub struct SearchHit {
    pub title: String,
    pub url: String,
}

pub trait Search {
    fn search(&self, query: &str, cache: &dyn UrlCache) -> Result<Vec<SearchHit>, HubError>;
}
