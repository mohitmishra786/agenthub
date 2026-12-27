//! Tier 4 reserves a memcage lease for ephemeral chrome-headless-shell.

use crate::{Browser, Page};
use hub_schema::HubError;
use memcage_core::LeaseHandle;
use std::time::Duration;

pub const IDLE_REAP: Duration = Duration::from_secs(60);

pub struct ChromeShell {
    pub lease: LeaseHandle,
}

impl Browser for ChromeShell {
    fn navigate(&self, _: &str) -> Result<Page, HubError> {
        Err(HubError::msg("chromiumoxide"))
    }
}
