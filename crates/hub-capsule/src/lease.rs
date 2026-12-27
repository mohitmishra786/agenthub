//! memcage owns process identity, signalling and reaping. The hub table only
//! interlocks with log pruning, never authorizes termination.
use crate::{Watch, launch};
use anyhow::{Context, Result};
use hub_schema::{Config, now};
use hub_store::{Store, rusqlite::params};
use memcage_core::{
    CriticalPressureAction, HardLimitAction, LeaseHandle, MachineProfile, MemoryBudget,
    PressureLevel, WatchdogCallback,
};
use memcage_lease::{
    process,
    process_group::{DEFAULT_GRACE, LeaderEvent, Lease as Group, new_lease_id},
    reaper::{self, IdleTracker},
    state::LeaseState,
    store::{LeaseRecord, LeaseStore, SqliteStore, StateDir},
};
use memcage_watchdog::{
    engine::EngineConfig,
    supervisor::{EndReason, Supervisor, SupervisorConfig, SystemCollector},
};
use std::{
    io::{self, Write},
    path::Path,
    process::{Command, ExitStatus, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};
use tokio::{net::unix::pipe, sync::oneshot};

pub fn recover(home: &Path) -> Result<()> {
    let mut store = StateDir::open(StateDir::default_path()?)?.store()?;
    let report = reaper::sweep_orphans(&mut store, DEFAULT_GRACE, false)?;
    if !report.unverified.is_empty() {
        eprintln!(
            "unverified process groups left untouched: {}",
            report.unverified.len()
        );
    }
    reconcile(home, &store)
}
pub fn reconcile(home: &Path, store: &SqliteStore) -> Result<()> {
    if !home.join("state.db").try_exists()? {
        return Ok(());
    }
    let mut db = Store::open(home)?;
    let tx = db
        .db
        .transaction_with_behavior(hub_store::rusqlite::TransactionBehavior::Immediate)?;
    let records = store.list()?;
    let rows = tx
        .prepare("SELECT id,pgid FROM leases")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i32>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    if !rows.is_empty() {
        let table = process::snapshot()?;
        for (id, group) in rows {
            if !records.iter().any(|r| r.handle.lease_id == id)
                && !table.iter().any(|p| p.pgid == group)
            {
                tx.execute("DELETE FROM leases WHERE id=?", [id])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Stop {
    pub id: String,
    send: Arc<dyn Fn() + Send + Sync>,
}
impl Stop {
    pub fn request(&self) {
        (self.send)()
    }
}
#[cfg(test)]
pub(crate) fn test_stop() -> (Stop, mpsc::Receiver<()>) {
    let (tx, rx) = mpsc::channel();
    (
        Stop {
            id: "test".into(),
            send: Arc::new(move || {
                let _ = tx.send(());
            }),
        },
        rx,
    )
}

pub struct Job {
    pub id: String,
    pub command: Command,
    pub policy: String,
    pub budget: MemoryBudget,
    pub label: String,
    pub watch: Option<Watch>,
    pub(crate) resources: crate::isolation::Resources,
    pub workdir: std::path::PathBuf,
}
impl Job {
    pub fn new(command: Command, label: &str, budget: MemoryBudget) -> Result<Self> {
        Ok(Self {
            id: new_lease_id()?,
            command,
            policy: String::new(),
            budget,
            label: label.into(),
            watch: None,
            resources: Default::default(),
            workdir: std::env::current_dir()?,
        })
    }
    pub fn piped(self, cfg: &Config) -> Result<Lease> {
        let (input, send) = io::pipe()?;
        let (recv, output) = io::pipe()?;
        let stdin = pipe::Sender::from_owned_fd(send.into())?;
        let stdout = pipe::Receiver::from_owned_fd(recv.into())?;
        let mut lease = self.start(cfg, [input.into(), output.into(), Stdio::inherit()])?;
        lease.stdin = Some(stdin);
        lease.stdout = Some(stdout);
        Ok(lease)
    }
    pub fn start(self, cfg: &Config, stdio: [Stdio; 3]) -> Result<Lease> {
        let budget = self.budget;
        budget.validate(MachineProfile::from_total_mb(
            cfg.machine_gb.saturating_mul(1024),
        ))?;
        let mut store = StateDir::open(StateDir::default_path()?)?.store()?;
        let hub = Store::open(&cfg.home)?;
        let (mut helper, mut gate) = launch::prepare(&self.command, &self.policy)?;
        let [input, output, error] = stdio;
        helper.stdin(input).stdout(output).stderr(error);
        let group = Group::spawn_as(self.id, &mut helper, DEFAULT_GRACE)?;
        drop(helper);
        let handle = group.handle().clone();
        let id = handle.lease_id.clone();
        store.upsert(&LeaseRecord {
            handle: handle.clone(),
            state: LeaseState::Active,
            budget,
            boot_id: process::boot_id()?,
            owner: process::current()?,
            members: vec![group.leader()],
            command: format!("hub {}", self.label),
            created_at: now() as u64,
        })?;
        let watch = self.watch;
        let result = (|| -> Result<Lease> {
            hub.db.execute(
                "INSERT INTO leases(id,pid,pgid,session) VALUES(?,?,?,?)",
                params![id, handle.pid, handle.pgid, self.label],
            )?;
            let (stop, run) = supervision(group, budget, watch.clone())?;
            if let Some(w) = &watch {
                w.connect(stop.clone())
            }
            let (tx, rx) = oneshot::channel();
            let home = cfg.home.clone();
            let key = id.clone();
            let mut running = StateDir::open(StateDir::default_path()?)?.store()?;
            let worker = thread::Builder::new()
                .name("hub-supervisor".into())
                .spawn(move || {
                    let result = run(&mut running);
                    if matches!(result, Ok((_, EndReason::Enforced(_))) | Err(_))
                        && let Some(w) = watch
                    {
                        w.save(true)
                    }
                    if running.get(&key).is_ok_and(|v| v.is_none())
                        && let Err(e) = forget(&home, &key)
                    {
                        eprintln!("lease metadata cleanup failed: {e}");
                    }
                    let _ = tx.send(result.map(|(s, _)| s));
                })?;
            let lease = Lease {
                handle,
                budget,
                stop,
                worker: Some(worker),
                _resources: self.resources,
                workdir: self.workdir,
                done: rx,
                stdin: None,
                stdout: None,
            };
            gate.write_all(&[1])?;
            Ok(lease)
        })();
        if result.is_err() {
            store.remove(&id)?;
            forget(&cfg.home, &id)?;
        }
        result
    }
}
fn forget(home: &Path, id: &str) -> Result<()> {
    Store::open(home)?
        .db
        .execute("DELETE FROM leases WHERE id=?", [id])?;
    Ok(())
}

pub struct Lease {
    _resources: crate::isolation::Resources,
    pub workdir: std::path::PathBuf,
    pub handle: LeaseHandle,
    pub budget: MemoryBudget,
    pub stdin: Option<pipe::Sender>,
    pub stdout: Option<pipe::Receiver>,
    stop: Stop,
    worker: Option<thread::JoinHandle<()>>,
    done: oneshot::Receiver<Result<ExitStatus>>,
}
impl Lease {
    pub fn finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(thread::JoinHandle::is_finished)
    }
    pub async fn wait(&mut self) -> Result<ExitStatus> {
        let status = (&mut self.done)
            .await
            .context("supervisor stopped unexpectedly")?;
        self.worker.take();
        status
    }
    pub async fn stop(&mut self) -> Result<()> {
        if self.worker.is_some() {
            self.stop.request();
            self.wait().await?;
        }
        Ok(())
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.stop.request();
            // Cancellation must not let the next harness race the retiring one.
            let _ = worker.join();
        }
    }
}

struct Browser;
impl WatchdogCallback for Browser {
    fn on_pressure(&self, _: PressureLevel) {}
    fn on_soft_limit(&self, _: &LeaseHandle) {}
}
type Run = Box<dyn FnOnce(&mut SqliteStore) -> Result<(ExitStatus, EndReason)> + Send>;
fn supervision(group: Group, budget: MemoryBudget, watch: Option<Watch>) -> Result<(Stop, Run)> {
    let id = group.handle().lease_id.clone();
    if cfg!(target_os = "macos") {
        let config = SupervisorConfig {
            engine: EngineConfig {
                on_hard_limit: HardLimitAction::Terminate,
                on_critical_pressure: CriticalPressureAction::Kill,
                ..Default::default()
            },
            sample_interval: Duration::from_millis(100),
            ..Default::default()
        };
        let callback: Arc<dyn WatchdogCallback> = match watch {
            Some(w) => Arc::new(w),
            None => Arc::new(Browser),
        };
        let supervisor = Supervisor::new(group, budget, config, SystemCollector, callback)?;
        let signal = supervisor.stop_handle();
        let stop = Stop {
            id,
            send: Arc::new(move || signal.stop(nix::libc::SIGTERM)),
        };
        Ok((
            stop,
            Box::new(move |db| {
                let out = supervisor.run(db, &mut |_, _| Ok(()))?;
                if let Some(err) = out.storage_error {
                    eprintln!("lease storage error: {err}");
                }
                Ok((out.status, out.reason))
            }),
        ))
    } else {
        // SystemCollector returns UnsupportedPlatform on Linux. Keep the real
        // group and identity tracker, without manufacturing memory samples.
        let (tx, rx) = mpsc::channel();
        let exited = tx.clone();
        group.on_exit(move || {
            let _ = exited.send(EndReason::Exited);
        })?;
        let stop = Stop {
            id,
            send: Arc::new(move || {
                let _ = tx.send(EndReason::Requested(nix::libc::SIGTERM));
            }),
        };
        Ok((stop, Box::new(move |db| track(group, budget, rx, db))))
    }
}
fn track(
    mut group: Group,
    budget: MemoryBudget,
    rx: mpsc::Receiver<EndReason>,
    db: &mut SqliteStore,
) -> Result<(ExitStatus, EndReason)> {
    let id = group.handle().lease_id.clone();
    let mut idle = IdleTracker::default();
    let start = Instant::now();
    let result = (|| -> Result<EndReason> {
        loop {
            if group.observe()? {
                db.record_progress(&id, LeaseState::Active, &group.members())?;
            }
            if matches!(group.poll_leader()?, Some(LeaderEvent::Exited)) {
                return Ok(EndReason::Exited);
            }
            if budget.idle_ttl_secs > 0 {
                let cpu = group
                    .members()
                    .into_iter()
                    .filter_map(|p| Some((p, process::cpu_time(p.pid)?)));
                if reaper::is_expired(&budget, idle.record(start.elapsed(), cpu)) {
                    return Ok(EndReason::IdleTtl);
                }
            }
            if let Ok(reason) = rx.recv_timeout(Duration::from_millis(100))
                && (reason != EndReason::Exited
                    || matches!(group.poll_leader()?, Some(LeaderEvent::Exited)))
            {
                return Ok(reason);
            }
        }
    })();
    let status = group.terminate()?;
    db.remove(&id)?;
    Ok((status, result?))
}
