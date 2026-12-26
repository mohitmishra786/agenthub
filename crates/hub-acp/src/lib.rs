//! One active harness, controlled through ACP or a wrapped PTY.

use hub_capsule::HibernateWake;
use hub_schema::{HarnessKind, HubError};
use memcage_core::LeaseHandle;

pub const SHELL_DESCRIPTION: &str = "interactive ACP shell";

pub trait Multiplexer: HibernateWake {
    fn switch(&self, next: HarnessKind) -> Result<(), HubError>;
    fn attach_pty(&self, active: &LeaseHandle) -> Result<(), HubError>;
}
