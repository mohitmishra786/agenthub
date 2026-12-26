//! Tiers 2 and 3 share an ephemeral Moli CDP pool with optional layout.

use crate::{Browser, Page};
use hub_schema::HubError;
use std::time::Duration;

pub const RECYCLE_AFTER_CONTEXTS: u32 = 25;
pub const H2_TIMEOUT: Duration = Duration::from_secs(15);

pub struct MoliPool {
    pub layout: bool,
}

impl Browser for MoliPool {
    fn navigate(&self, _: &str) -> Result<Page, HubError> {
        Err(HubError::NotImplemented("Moli CDP"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_modes_are_inert() {
        for layout in [false, true] {
            let pool = MoliPool { layout };
            assert!(matches!(
                pool.navigate("about:blank"),
                Err(HubError::NotImplemented("Moli CDP"))
            ));
        }
    }
}
