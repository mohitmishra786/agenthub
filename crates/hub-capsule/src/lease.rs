//! memcage owns process identity, signalling and reaping. The hub table only
//! interlocks with log pruning, never authorizes termination.
use crate::{Watch, denials};
use anyhow::{Context, Result, ensure};
use hub_schema::{Config, now};
use hub_store::{Run, RunEnd, Store, rusqlite::params};
use memcage_core::{
    CriticalPressureAction, HardLimitAction, LeaseEnd, LeaseHandle, MachineProfile, MemcageError,
    MemoryBudget, PressureLevel, WatchdogCallback,
};
use memcage_lease::{
    process::{self, ProcessId},
    process_group::{DEFAULT_GRACE, Lease as Group, new_lease_id},
    reaper,
    state::LeaseState,
    store::{LeaseRecord, LeaseStore, SqliteStore, StateDir},
};
use memcage_seatbelt::launcher::{LaunchError, Launcher, PendingLaunch};
use memcage_watchdog::{
    engine::{Cause, EngineConfig},
    supervisor::{Collector, EndReason, Outcome, Supervisor, SupervisorConfig, SystemCollector},
};
use nix::libc::{SIGCONT, SIGTERM};
use std::{
    fmt,
    os::fd::OwnedFd,
    path::Path,
    process::{Command, ExitStatus, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{net::unix::pipe, sync::oneshot};

/// Time between the idle warning, which saves a capsule, and the idle end.
pub const IDLE_WARNING: Duration = Duration::from_secs(30);
/// Longest wait for the capsule of an agent that has already ended.
const CAPSULE_TIMEOUT: Duration = Duration::from_secs(10);

/// The leases of this machine. Two programs that start at the same time can both find a
/// new database there, and memcage 0.1.1 does not wait while the other one sets it up.
pub fn registry() -> Result<SqliteStore> {
    let state = StateDir::open(StateDir::default_path()?)?;
    let start = Instant::now();
    loop {
        match state.store() {
            Err(MemcageError::Storage(e))
                if e.contains("locked") && start.elapsed() < Duration::from_secs(15) =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            store => return Ok(store?),
        }
    }
}
pub fn recover(home: &Path) -> Result<()> {
    let mut store = registry()?;
    let report = reaper::sweep_orphans(&mut store, DEFAULT_GRACE, false)?;
    if !report.unverified.is_empty() {
        hub_schema::notice(&format!(
            "unverified process groups left untouched: {}",
            report.unverified.len()
        ));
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
    // Whoever supervised these is gone too.
    tx.execute(
        "UPDATE runs SET ended=started,end='lost' WHERE end IS NULL AND id NOT IN (SELECT id FROM leases)",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

/// Ends a lease from any thread.
#[derive(Clone)]
pub(crate) struct Stop(Arc<dyn Fn() + Send + Sync>);
impl Stop {
    pub fn request(&self) {
        (self.0)()
    }
}
#[cfg(test)]
pub(crate) fn test_stop() -> (Stop, std::sync::mpsc::Receiver<()>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let stop = Stop(Arc::new(move || {
        let _ = tx.send(());
    }));
    (stop, rx)
}

/// Streams of a new command.
enum Streams {
    /// Pipes to the hub. Errors go where those of the hub go, and the last ones of an
    /// agent are kept for its report.
    Pipes,
    /// A session of its own on this terminal.
    Terminal(OwnedFd),
}

/// A command that will run under supervision. The hub is its own launch helper, so
/// its `main` has to call [`dispatch`](crate::dispatch) first.
pub struct Job {
    pub id: String,
    pub command: Command,
    /// Seatbelt policy. Empty for guests, which their own backend isolates.
    pub policy: String,
    pub budget: MemoryBudget,
    pub label: String,
    pub watch: Option<Watch>,
    /// Keeps error messages from the terminal, also without `watch`.
    pub quiet: bool,
    /// Shows what the watchdog measures.
    pub meter: Arc<Meter>,
    pub(crate) resources: crate::isolation::Resources,
    /// Skills that the policy protects.
    pub(crate) skills: Vec<std::path::PathBuf>,
    pub workdir: std::path::PathBuf,
    /// Folder that the command may change, around `workdir`.
    pub project: std::path::PathBuf,
    /// How `ah telemetry` lists it, unless `kind` is empty.
    pub run: Run,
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
            quiet: false,
            meter: Default::default(),
            resources: Default::default(),
            skills: vec![],
            workdir: std::env::current_dir()?,
            project: std::env::current_dir()?,
            run: Run::default(),
        })
    }
    pub fn piped(self, cfg: &Config) -> Result<Lease> {
        self.start(cfg, Streams::Pipes)
    }
    /// Runs the command in a session of its own on `terminal`. The caller keeps the
    /// other end of the pair and has to read it.
    pub fn on_terminal(self, cfg: &Config, terminal: OwnedFd) -> Result<Lease> {
        self.start(cfg, Streams::Terminal(terminal))
    }
    /// The command, held back until its lease is recorded.
    fn hold(&self) -> Result<(Command, PendingLaunch)> {
        // The supervisor ends a start that takes too long.
        let launcher = Launcher::current_exe()?.timeout(Duration::MAX);
        let program = self.command.get_program();
        let (mut helper, pending) = if self.policy.is_empty() {
            launcher.unconfined(program)?
        } else {
            launcher.confined(&self.policy, program)?
        };
        helper.args(self.command.get_args());
        for (name, value) in self.command.get_envs() {
            match value {
                Some(value) => helper.env(name, value),
                None => helper.env_remove(name),
            };
        }
        if let Some(dir) = self.command.get_current_dir() {
            helper.current_dir(dir);
        }
        Ok((helper, pending))
    }
    fn start(self, cfg: &Config, streams: Streams) -> Result<Lease> {
        let budget = self.budget;
        budget.validate(MachineProfile::from_total_mb(
            cfg.machine_gb.saturating_mul(1024),
        ))?;
        let mut store = registry()?;
        let hub = Store::open(&cfg.home)?;
        let (mut helper, pending) = self.hold()?;
        let terminal = matches!(streams, Streams::Terminal(_));
        let mut group = match streams {
            Streams::Pipes => {
                helper.stdin(Stdio::piped()).stdout(Stdio::piped());
                if self.watch.is_some() || self.quiet {
                    helper.stderr(Stdio::piped());
                }
                Group::spawn_as(self.id, &mut helper, DEFAULT_GRACE)?
            }
            Streams::Terminal(terminal) => {
                Group::spawn_on_terminal(self.id, &mut helper, DEFAULT_GRACE, terminal)?
            }
        };
        let stdio = group.take_stdio();
        let errors = stdio.stderr.map(tail);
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
        let skills = self.skills;
        let refused = self.resources.proxy.as_ref().map(|p| p.report());
        let confined = !self.policy.is_empty() && watch.is_some();
        let program = self.command.get_program().to_string_lossy().into_owned();
        let started = Instant::now();
        let result = (|| -> Result<Lease> {
            hub.db.execute(
                "INSERT INTO leases(id,pid,pgid,session) VALUES(?,?,?,?)",
                params![id, handle.pid, handle.pgid, self.label],
            )?;
            if !self.run.kind.is_empty() {
                hub.run_started(&id, &self.run, budget.soft_limit_mb, budget.hard_limit_mb)?;
            }
            let stdin = stdio
                .stdin
                .map(|pipe| pipe::Sender::from_owned_fd(pipe.into()))
                .transpose()?;
            let stdout = stdio
                .stdout
                .map(|pipe| pipe::Receiver::from_owned_fd(pipe.into()))
                .transpose()?;
            let notices = Arc::new(Notices::default());
            let supervisor = supervise(
                group,
                budget,
                watch.clone(),
                notices.clone(),
                self.meter.clone(),
            )?;
            let signal = supervisor.stop_handle();
            let stop = Stop(Arc::new(move || signal.stop(SIGTERM)));
            if let Some(w) = &watch {
                w.connect(stop.clone())
            }
            // From here on, recovery can clean up after a crash of the hub. Starting
            // blocks, so it must not happen on a thread of the async runtime.
            let launch = thread::Builder::new()
                .name("hub-launch".into())
                .spawn(move || pending.start())?;
            let (tx, rx) = oneshot::channel();
            let home = cfg.home.clone();
            let (key, label) = (id.clone(), self.label);
            let mut running = registry()?;
            let worker = thread::Builder::new()
                .name("hub-supervisor".into())
                .spawn(move || {
                    let outcome = supervisor.run(&mut running, &mut |group, _| {
                        // No shell could wake an agent that was suspended on a
                        // terminal of its own, such as by Ctrl+Z.
                        if terminal {
                            group.signal(SIGCONT)
                        } else {
                            Ok(())
                        }
                    });
                    let capsule = watch.and_then(|w| w.settle(CAPSULE_TIMEOUT));
                    if running.get(&key).is_ok_and(|v| v.is_none())
                        && let Err(e) = forget(&home, &key)
                    {
                        hub_schema::notice(&format!("lease metadata cleanup failed: {e}"));
                    }
                    let failure = launch.join().ok().and_then(Result::err);
                    let peak = outcome.as_ref().ok().map(|o| o.peak_footprint_bytes >> 20);
                    let mut ended = finish(label, &program, outcome, failure, capsule);
                    let saved = Store::open(&home).and_then(|s| {
                        s.run_ended(
                            &key,
                            &RunEnd {
                                peak_mb: peak,
                                soft_limits: notices.soft.load(Relaxed),
                                pressure_warnings: notices.pressure.load(Relaxed),
                                end: ended.as_ref().map_or("failed", |e| end_name(e.end)),
                                code: ended.as_ref().ok().and_then(|e| e.status.code()),
                            },
                        )
                    });
                    if let Err(e) = saved {
                        hub_schema::notice(&format!("the end of the run was not recorded: {e}"));
                    }
                    if let Ok(ended) = &mut ended
                        && ended.end == LeaseEnd::Exited
                        && !ended.status.success()
                    {
                        // Whoever holds the pipe may outlive the agent.
                        ended.errors = errors
                            .and_then(|e| e.recv_timeout(Duration::from_millis(500)).ok())
                            .unwrap_or_default();
                        // Interrupted agents have no other cause.
                        if confined && !matches!(ended.status.code(), Some(130 | 143) | None) {
                            let seconds = started.elapsed().as_secs() + 2;
                            ended.hints =
                                denials::explain(&key, seconds, &skills, refused.is_some());
                        }
                    }
                    if let Ok(ended) = &mut ended {
                        ended.refused = refused.and_then(|report| report());
                    }
                    let _ = tx.send(ended);
                })?;
            Ok(Lease {
                handle,
                budget,
                stop,
                worker: Some(worker),
                _resources: self.resources,
                workdir: self.workdir,
                done: rx,
                stdin,
                stdout,
            })
        })();
        if result.is_err() {
            store.remove(&id)?;
            forget(&cfg.home, &id)?;
        }
        result
    }
}
/// How a command ended.
#[derive(Debug)]
pub struct Ended {
    pub label: String,
    pub status: ExitStatus,
    pub end: LeaseEnd,
    /// Capsule that was saved because of the end.
    pub capsule: Option<String>,
    /// The last lines that a failed agent wrote to its error output, if that was a pipe.
    pub errors: String,
    /// What the sandbox denied to an agent that failed.
    pub hints: Vec<String>,
    /// Hosts that the allowlist refused.
    pub refused: Option<String>,
}
impl Ended {
    /// Fails with the reason unless the command itself reported success.
    pub fn success(&self) -> Result<()> {
        ensure!(
            self.end == LeaseEnd::Exited && self.status.success(),
            "{self}"
        );
        Ok(())
    }
}
impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.end == LeaseEnd::Exited {
            // The status names itself, such as "exit status: 1".
            write!(f, "{} ended with {}", self.label, self.status)?;
        } else {
            write!(
                f,
                "{} was terminated because {}",
                self.label,
                explain(self.end)
            )?;
        }
        if let Some(id) = &self.capsule {
            write!(f, ". Handoff capsule: {id}")?;
        }
        for hint in self.refused.iter().chain(&self.hints) {
            write!(f, "\n  {hint}")?;
        }
        Ok(())
    }
}
/// Completes the sentence "it was terminated because".
pub(crate) fn explain(end: LeaseEnd) -> String {
    match end {
        LeaseEnd::Exited => "it exited".into(),
        LeaseEnd::HardLimit { footprint_mb } => {
            format!("its footprint of {footprint_mb} MiB reached the hard limit")
        }
        LeaseEnd::CriticalPressure => "the memory pressure of the system became critical".into(),
        LeaseEnd::IdleTtl => "it was idle for as long as its budget allows".into(),
        LeaseEnd::Requested { .. } => "the hub stopped it".into(),
        _ => "it could not be supervised any longer".into(),
    }
}
/// Passes errors on and returns the last of them at the end.
fn tail(mut pipe: std::process::ChildStderr) -> mpsc::Receiver<String> {
    const KEEP: usize = 2048;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut buffer, mut last) = ([0; 4096], Vec::new());
        while let Ok(n @ 1..) = pipe.read(&mut buffer) {
            if hub_schema::plain_terminal() {
                let _ = std::io::stderr().write_all(&buffer[..n]);
            }
            last.extend_from_slice(&buffer[..n]);
            let excess = last.len().saturating_sub(KEEP);
            last.drain(..excess);
        }
        let _ = tx.send(String::from_utf8_lossy(&last).trim().to_owned());
    });
    rx
}
/// What to do about a command that could not even start.
fn advice(program: &str, error: &LaunchError) -> Option<String> {
    let kind = match error {
        LaunchError::Execute(e) => e.kind(),
        LaunchError::Policy(_) => {
            return Some(
                "the kernel rejected its sandbox policy. Check the paths in [presets]".into(),
            );
        }
        _ => return None,
    };
    Some(match kind {
        std::io::ErrorKind::NotFound => {
            format!(
                "`{program}` or the interpreter in its first line is missing. Install it and check PATH"
            )
        }
        std::io::ErrorKind::PermissionDenied => format!(
            "`{program}` is not executable, or the sandbox does not let it run. Allow its folder with --allow-read, or try --no-sandbox"
        ),
        _ => return None,
    })
}
fn finish(
    label: String,
    program: &str,
    outcome: memcage_core::Result<Outcome>,
    failure: Option<LaunchError>,
    capsule: Option<String>,
) -> Result<Ended> {
    let outcome = outcome.with_context(|| format!("{label} could not be supervised"))?;
    if let Some(err) = outcome.storage_error {
        hub_schema::notice(&format!("lease storage error: {err}"));
    }
    let status = outcome.status;
    let end = match outcome.reason {
        EndReason::Exited => LeaseEnd::Exited,
        EndReason::Enforced(Cause::HardLimit) => LeaseEnd::HardLimit {
            footprint_mb: outcome.peak_footprint_bytes >> 20,
        },
        EndReason::Enforced(Cause::CriticalPressure) => LeaseEnd::CriticalPressure,
        EndReason::IdleTtl => LeaseEnd::IdleTtl,
        EndReason::Requested(signal) => LeaseEnd::Requested { signal },
    };
    // The helper has a status of its own only if it could not start the command.
    if let Some(error) = failure
        && end == LeaseEnd::Exited
        && status.code() == Some(error.exit_code().into())
    {
        let advice = advice(program, &error);
        let error = anyhow::Error::new(error);
        return Err(match advice {
            Some(advice) => error.context(format!("{label} did not start: {advice}")),
            None => error.context(format!("{label} did not start")),
        });
    }
    Ok(Ended {
        label,
        status,
        end,
        capsule,
        errors: String::new(),
        hints: vec![],
        refused: None,
    })
}
/// Reserves the right to run one more agent. It ends with the returned file.
pub(crate) fn slot(cfg: &Config) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = cfg.home.join("agents");
    hub_schema::private_dir(&dir)?;
    for n in 0..cfg.max_agents {
        let file = std::fs::File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join(format!("slot-{n}.lock")))?;
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    anyhow::bail!(
        "{0} agents are running already, which is the limit (max_agents = {0} in config.toml). End one first",
        cfg.max_agents
    )
}
/// Says so when the machine is short of memory before another agent starts.
pub(crate) fn warn_about_memory(cfg: &Config) {
    if cfg.quiet {
        return;
    }
    if let Ok(level @ (PressureLevel::Warning | PressureLevel::Critical)) =
        Sensors::default().pressure()
    {
        let level = if level == PressureLevel::Critical {
            "critical"
        } else {
            "high"
        };
        hub_schema::notice(&format!(
            "warning: the memory pressure of this Mac is {level}. The agent may use up to {} MB and is ended if the pressure becomes critical",
            cfg.harness_mb
        ));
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
    done: oneshot::Receiver<Result<Ended>>,
}
impl Lease {
    pub fn finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(thread::JoinHandle::is_finished)
    }
    pub async fn wait(&mut self) -> Result<Ended> {
        let ended = (&mut self.done)
            .await
            .context("supervisor stopped unexpectedly")?;
        self.worker.take();
        ended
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

/// What memcage reported about a lease.
#[derive(Default)]
struct Notices {
    soft: AtomicU32,
    pressure: AtomicU32,
}
/// Counts the notices and passes them on to the watch of an agent.
struct Counter {
    notices: Arc<Notices>,
    watch: Option<Watch>,
}
impl WatchdogCallback for Counter {
    fn on_pressure(&self, level: PressureLevel) {
        if level != PressureLevel::Normal {
            self.notices.pressure.fetch_add(1, Relaxed);
        }
        if let Some(w) = &self.watch {
            w.on_pressure(level);
        }
    }
    fn on_soft_limit(&self, lease: &LeaseHandle) {
        self.notices.soft.fetch_add(1, Relaxed);
        if let Some(w) = &self.watch {
            w.on_soft_limit(lease);
        }
    }
    fn on_idle_warning(&self, lease: &LeaseHandle, remaining: Duration) {
        if let Some(w) = &self.watch {
            w.on_idle_warning(lease, remaining);
        }
    }
    fn on_ended(&self, lease: &LeaseHandle, end: LeaseEnd) {
        if let Some(w) = &self.watch {
            w.on_ended(lease, end);
        }
    }
}
/// Names the end of a run in the store.
fn end_name(end: LeaseEnd) -> &'static str {
    match end {
        LeaseEnd::Exited => "exited",
        LeaseEnd::HardLimit { .. } => "hard_limit",
        LeaseEnd::CriticalPressure => "critical_pressure",
        LeaseEnd::IdleTtl => "idle",
        LeaseEnd::Requested { .. } => "stopped",
        _ => "failed",
    }
}
fn supervise(
    group: Group,
    budget: MemoryBudget,
    watch: Option<Watch>,
    notices: Arc<Notices>,
    meter: Arc<Meter>,
) -> Result<Supervisor<Sensors>> {
    let config = SupervisorConfig {
        engine: EngineConfig {
            on_hard_limit: HardLimitAction::Terminate,
            on_critical_pressure: CriticalPressureAction::Kill,
            ..Default::default()
        },
        // Measuring four times a second takes half a percent of a core for each
        // quiet agent, and ten times takes more than one.
        sample_interval: Duration::from_millis(250),
        refresh_interval: Duration::from_secs(1),
        ..Default::default()
    };
    let callback = Arc::new(Counter { notices, watch });
    let sensors = Sensors { meter };
    Ok(Supervisor::new(group, budget, config, sensors, callback)?.with_idle_warning(IDLE_WARNING))
}

/// The last measurements of the watchdog, for a display that has no timer of its own.
#[derive(Default)]
pub struct Meter {
    footprint_mb: AtomicU64,
    /// Zero for normal, one for elevated and two for critical.
    pressure: AtomicU8,
    changed: OnceLock<Box<dyn Fn() + Send + Sync>>,
}
impl Meter {
    /// Footprint of the whole process group.
    pub fn footprint_mb(&self) -> u64 {
        self.footprint_mb.load(Relaxed)
    }
    /// Pressure of the system.
    pub fn pressure(&self) -> PressureLevel {
        match self.pressure.load(Relaxed) {
            0 => PressureLevel::Normal,
            1 => PressureLevel::Warning,
            _ => PressureLevel::Critical,
        }
    }
    /// Calls `f` after changes that are worth showing.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.changed.set(Box::new(f));
    }
    fn weigh(&self, mb: u64) {
        // Every agent allocates a little all the time.
        if self.footprint_mb().abs_diff(mb) >= 5 {
            self.footprint_mb.store(mb, Relaxed);
            self.notify();
        }
    }
    fn press(&self, level: PressureLevel) {
        let level = match level {
            PressureLevel::Normal => 0,
            PressureLevel::Warning => 1,
            _ => 2,
        };
        if self.pressure.swap(level, Relaxed) != level {
            self.notify();
        }
    }
    fn notify(&self) {
        if let Some(f) = self.changed.get() {
            f();
        }
    }
}

/// Measures the running system. memcage cannot do that on Linux, where only the end
/// of the command, the idle TTL and requests to stop are supervised.
#[derive(Default)]
struct Sensors {
    meter: Arc<Meter>,
}
impl Collector for Sensors {
    fn footprint_bytes(&mut self, members: &[ProcessId]) -> memcage_core::Result<u64> {
        let bytes = if cfg!(target_os = "macos") {
            SystemCollector.footprint_bytes(members)?
        } else {
            0
        };
        self.meter.weigh(bytes >> 20);
        Ok(bytes)
    }
    fn pressure(&mut self) -> memcage_core::Result<PressureLevel> {
        let level = Self::level()?;
        self.meter.press(level);
        Ok(level)
    }
}
impl Sensors {
    fn level() -> memcage_core::Result<PressureLevel> {
        // Tests must not depend on how busy the machine is. The variable names a
        // file, so that a test can change the level. Release builds ignore it.
        #[cfg(debug_assertions)]
        if let Some(path) = std::env::var_os("AGENTHUB_TEST_PRESSURE") {
            return Ok(match std::fs::read_to_string(path)?.trim() {
                "critical" => PressureLevel::Critical,
                "warning" => PressureLevel::Warning,
                _ => PressureLevel::Normal,
            });
        }
        if cfg!(target_os = "macos") {
            SystemCollector.pressure()
        } else {
            Ok(PressureLevel::Normal)
        }
    }
}
