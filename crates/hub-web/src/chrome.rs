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
        Err(HubError::NotImplemented("chromiumoxide"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_is_inert_even_with_a_lease() {
        let shell = ChromeShell {
            lease: LeaseHandle {
                lease_id: "fixture".into(),
                pgid: 123,
                pid: 123,
            },
        };
        assert!(matches!(
            shell.navigate("about:blank"),
            Err(HubError::NotImplemented("chromiumoxide"))
        ));
    }
}
