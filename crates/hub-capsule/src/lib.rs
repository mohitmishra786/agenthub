//! Persist handoff state before retiring the outgoing harness lease.

use hub_schema::{HandoffCapsule, HarnessKind, HubError};
use hub_store::BlobStore;
use memcage_core::LeaseHandle;

pub trait CapsuleBuilder {
    fn build(&self, session_id: &str, archive: &dyn BlobStore) -> Result<HandoffCapsule, HubError>;
}

pub trait HibernateWake {
    fn hibernate(&self, active: &LeaseHandle) -> Result<HandoffCapsule, HubError>;
    fn wake(&self, next: HarnessKind, capsule: &HandoffCapsule) -> Result<LeaseHandle, HubError>;
}
