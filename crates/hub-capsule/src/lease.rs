//! Process-group fallback. No native sandbox or physical memory enforcement.
use anyhow::{Context, Result, ensure};
use hub_schema::Config;
use hub_store::{Store, rusqlite::params};
use memcage_core::{LeaseHandle, MachineProfile, MemoryBudget};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::process::{Child, Command};

pub trait Supervisor {
    fn spawn(
        &self,
        cmd: &mut Command,
        cfg: &Config,
        session: &str,
        budget: MemoryBudget,
    ) -> Result<Lease>;
    fn native_enforcement(&self) -> bool;
}
pub struct Posix;
pub struct Lease {
    pub child: Child,
    pub handle: LeaseHandle,
    pub budget: MemoryBudget,
    home: PathBuf,
    closed: bool,
}
impl Supervisor for Posix {
    fn native_enforcement(&self) -> bool {
        false
    }
    fn spawn(
        &self,
        cmd: &mut Command,
        cfg: &Config,
        session: &str,
        budget: MemoryBudget,
    ) -> Result<Lease> {
        budget.validate(MachineProfile::Custom {
            total_mb: cfg.machine_gb.saturating_mul(1024),
        })?;
        ensure!(budget.idle_ttl_secs > 0, "missing idle timeout");
        let s = Store::open(&cfg.home)?;
        let child = cmd
            .kill_on_drop(true)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let pid = i32::try_from(child.id().context("missing pid")?)?;
        let handle = LeaseHandle {
            lease_id: format!("{session}-{pid}"),
            pid,
            pgid: pid,
        };
        let lease = Lease {
            child,
            handle,
            budget,
            home: cfg.home.clone(),
            closed: false,
        };
        s.db.execute(
            "INSERT OR REPLACE INTO leases VALUES(?,?,?,?)",
            params![lease.handle.lease_id, pid, pid, session],
        )?;
        Ok(lease)
    }
}
impl Lease {
    fn signal(&self, sig: Signal) {
        let _ = killpg(Pid::from_raw(self.handle.pgid), sig);
    }
    fn forget(&mut self) {
        if let Ok(db) = Store::open(&self.home) {
            let _ = db
                .db
                .execute("DELETE FROM leases WHERE id=?", [&self.handle.lease_id]);
        }
        self.closed = true;
    }
    pub async fn stop(&mut self) -> Result<()> {
        if !self.closed {
            self.signal(Signal::SIGTERM);
            let _ = tokio::time::timeout(Duration::from_millis(120), self.child.wait()).await;
            self.signal(Signal::SIGKILL);
            self.child.wait().await?;
            self.forget();
        }
        Ok(())
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if !self.closed {
            self.signal(Signal::SIGKILL);
            let _ = self.child.try_wait();
            self.forget();
        }
    }
}
