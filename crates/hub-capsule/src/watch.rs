//! Turns memcage's lifecycle notices into handoff capsules. They arrive one after
//! another on memcage's notification thread, which never delays enforcement.
use crate::{
    lease::{Stop, explain},
    snapshot,
};
use hub_store::Store;
use memcage_core::{LeaseEnd, LeaseHandle, PressureLevel, WatchdogCallback};
use std::{
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock},
    time::Duration,
};
use tokio::sync::mpsc;

/// An agent that ended with a capsule to continue from.
#[derive(Debug)]
pub struct Retired {
    pub lease: String,
    pub capsule: String,
    pub reason: String,
}

#[derive(Clone)]
pub struct Watch(Arc<Inner>);
struct Inner {
    home: PathBuf,
    state: Mutex<State>,
    ended: Condvar,
    stop: OnceLock<Stop>,
    events: mpsc::UnboundedSender<Retired>,
}
struct State {
    root: PathBuf,
    session: String,
    goal: String,
    /// Somebody waits for the agent or looks at its terminal.
    busy: bool,
    /// Tells a capsule of this turn from one of an earlier turn.
    turn: u64,
    /// The agent used too much memory during a turn and hibernates after it.
    due: bool,
    /// Why the hub ends the lease itself. The capsule is saved by then.
    retiring: Option<&'static str>,
    capsule: Option<String>,
    ended: bool,
}
impl Watch {
    /// Watches an agent that is in use until [`Watch::rest`] is called.
    pub fn new(
        home: PathBuf,
        session: String,
        goal: String,
        events: mpsc::UnboundedSender<Retired>,
    ) -> anyhow::Result<Self> {
        Ok(Self(Arc::new(Inner {
            home,
            state: Mutex::new(State {
                root: std::env::current_dir()?,
                session,
                goal,
                busy: true,
                turn: 0,
                due: false,
                retiring: None,
                capsule: None,
                ended: false,
            }),
            ended: Condvar::new(),
            stop: OnceLock::new(),
            events,
        })))
    }
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap()
    }
    pub fn root(&self, root: PathBuf) {
        self.state().root = root;
    }
    /// A turn starts. The agent is in use until [`Watch::rest`].
    pub fn context(&self, root: PathBuf, session: String, goal: String) {
        let mut state = self.state();
        (state.root, state.session, state.goal) = (root, session, goal);
        state.busy = true;
        state.turn += 1;
        state.capsule = None;
    }
    /// The turn is over. Hibernates an agent that reached its soft limit during it.
    pub fn rest(&self) {
        let due = {
            let mut state = self.state();
            state.busy = false;
            std::mem::take(&mut state.due)
        };
        if due {
            self.hibernate("it reached its soft memory limit");
        }
    }
    pub(crate) fn connect(&self, stop: Stop) {
        let _ = self.0.stop.set(stop);
    }
    /// Waits until the last notice was handled, so that the end of this program
    /// cannot interrupt saving a capsule.
    pub(crate) fn settle(&self, limit: Duration) -> Option<String> {
        let (state, _) = self
            .0
            .ended
            .wait_timeout_while(self.state(), limit, |state| !state.ended)
            .unwrap();
        state.capsule.clone().filter(|_| state.ended)
    }
    fn save(&self, partial: bool) -> anyhow::Result<()> {
        let (root, session, goal, turn) = {
            let state = self.state();
            (
                state.root.clone(),
                state.session.clone(),
                state.goal.clone(),
                state.turn,
            )
        };
        let id = snapshot(&Store::open(&self.0.home)?, &root, &session, &goal, partial)?;
        let mut state = self.state();
        if state.turn == turn {
            state.capsule = Some(id);
        }
        Ok(())
    }
    /// Ends an agent that nobody uses, once its capsule is complete. Leaves it
    /// alone when it cannot be saved or is used again meanwhile.
    fn hibernate(&self, reason: &'static str) {
        if self.state().busy || self.save(false).is_err() {
            return;
        }
        let mut state = self.state();
        if state.busy || state.capsule.is_none() {
            return;
        }
        state.retiring = Some(reason);
        drop(state);
        if let Some(stop) = self.0.stop.get() {
            stop.request();
        }
    }
}
impl WatchdogCallback for Watch {
    /// Elevated pressure is normal on a small machine, so it only ends agents that
    /// nobody uses. memcage itself ends all of them once it is critical.
    fn on_pressure(&self, level: PressureLevel) {
        if level == PressureLevel::Warning {
            self.hibernate("the memory pressure of the system rose");
        }
    }
    fn on_soft_limit(&self, _: &LeaseHandle) {
        let busy = {
            let mut state = self.state();
            state.due = state.busy;
            state.busy
        };
        if !busy {
            self.hibernate("it reached its soft memory limit");
        }
    }
    fn on_idle_warning(&self, _: &LeaseHandle, _: Duration) {
        // It ends in any case, so an incomplete capsule is better than none.
        if self.save(false).is_err() {
            let _ = self.save(true);
        }
    }
    fn on_ended(&self, lease: &LeaseHandle, end: LeaseEnd) {
        let retiring = self.state().retiring;
        let reason = match end {
            LeaseEnd::Exited | LeaseEnd::Requested { .. } => retiring.map(str::to_owned),
            LeaseEnd::IdleTtl if self.state().capsule.is_some() => Some(explain(end)),
            _ => {
                if self.save(true).is_err() {
                    hub_schema::notice("watchdog capsule persistence failed");
                }
                Some(explain(end))
            }
        };
        let mut state = self.state();
        if reason.is_none() {
            // Left over from an idle period that ended in time.
            state.capsule = None;
        }
        if let (Some(reason), Some(capsule)) = (reason, state.capsule.clone()) {
            let _ = self.0.events.send(Retired {
                lease: lease.lease_id.clone(),
                capsule,
                reason,
            });
        }
        state.ended = true;
        self.0.ended.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::Path, process::Command, sync::mpsc::Receiver};

    struct Agent {
        dir: tempfile::TempDir,
        watch: Watch,
        stopped: Receiver<()>,
        events: mpsc::UnboundedReceiver<Retired>,
        handle: LeaseHandle,
    }
    fn agent(repository: bool) -> anyhow::Result<Agent> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("work");
        std::fs::create_dir(&root)?;
        if repository {
            git(&root, &["init", "-q"])?;
            git(
                &root,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.org",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "first",
                ],
            )?;
        }
        let (tx, events) = mpsc::unbounded_channel();
        let watch = Watch::new(
            dir.path().join("state"),
            "session".into(),
            "goal".into(),
            tx,
        )?;
        watch.root(root);
        let (stop, stopped) = crate::lease::test_stop();
        watch.connect(stop);
        Ok(Agent {
            dir,
            watch,
            stopped,
            events,
            handle: LeaseHandle {
                lease_id: "test".into(),
                pid: 1,
                pgid: 1,
            },
        })
    }
    fn git(root: &Path, args: &[&str]) -> anyhow::Result<()> {
        let status = Command::new("git").args(args).current_dir(root).status()?;
        anyhow::ensure!(status.success(), "git failed");
        Ok(())
    }
    impl Agent {
        fn partial(&self, id: &str) -> anyhow::Result<bool> {
            let db = Store::open(&self.dir.path().join("state"))?;
            Ok(db
                .db
                .query_row("SELECT partial FROM capsules WHERE id=?", [id], |r| {
                    r.get(0)
                })?)
        }
        fn end(&mut self, end: LeaseEnd) -> Option<Retired> {
            self.watch.on_ended(&self.handle, end);
            self.events.try_recv().ok()
        }
    }

    #[test]
    fn elevated_pressure_spares_an_agent_in_use() -> anyhow::Result<()> {
        let mut a = agent(true)?;
        a.watch.on_pressure(PressureLevel::Warning);
        assert!(a.stopped.try_recv().is_err());
        a.watch.rest();
        a.watch.on_pressure(PressureLevel::Normal);
        assert!(a.stopped.try_recv().is_err());
        a.watch.on_pressure(PressureLevel::Warning);
        a.stopped.try_recv()?;
        let event = a.end(LeaseEnd::Requested { signal: 15 }).unwrap();
        assert_eq!(event.lease, "test");
        assert!(event.reason.contains("pressure"));
        assert!(!a.partial(&event.capsule)?);
        Ok(())
    }
    #[test]
    fn soft_limit_waits_for_the_end_of_the_turn() -> anyhow::Result<()> {
        let mut a = agent(true)?;
        a.watch.on_soft_limit(&a.handle);
        assert!(a.stopped.try_recv().is_err());
        a.watch.rest();
        a.stopped.try_recv()?;
        let event = a.end(LeaseEnd::Requested { signal: 15 }).unwrap();
        assert!(event.reason.contains("soft memory limit"));
        Ok(())
    }
    #[test]
    fn an_unsaved_agent_keeps_running() -> anyhow::Result<()> {
        let a = agent(false)?;
        a.watch.rest();
        a.watch.on_pressure(PressureLevel::Warning);
        a.watch.on_soft_limit(&a.handle);
        assert!(a.stopped.try_recv().is_err());
        Ok(())
    }
    #[test]
    fn every_forced_end_leaves_a_capsule() -> anyhow::Result<()> {
        for end in [
            LeaseEnd::HardLimit { footprint_mb: 9 },
            LeaseEnd::CriticalPressure,
            LeaseEnd::IdleTtl,
            LeaseEnd::Failed,
        ] {
            let mut a = agent(false)?;
            let event = a.end(end).unwrap();
            assert!(a.partial(&event.capsule)?);
            assert_eq!(a.watch.settle(Duration::ZERO), Some(event.capsule));
            assert_eq!(event.reason, explain(end));
        }
        for end in [LeaseEnd::Exited, LeaseEnd::Requested { signal: 15 }] {
            let mut a = agent(false)?;
            assert!(a.end(end).is_none());
            assert_eq!(a.watch.settle(Duration::ZERO), None);
        }
        Ok(())
    }
    #[test]
    fn idle_end_uses_the_capsule_of_the_warning() -> anyhow::Result<()> {
        let mut a = agent(true)?;
        a.watch.rest();
        a.watch.on_idle_warning(&a.handle, Duration::from_secs(30));
        assert!(a.stopped.try_recv().is_err());
        let event = a.end(LeaseEnd::IdleTtl).unwrap();
        assert!(!a.partial(&event.capsule)?);

        // A warned agent that was used again and then exits leaves nothing.
        let mut a = agent(true)?;
        a.watch.on_idle_warning(&a.handle, Duration::from_secs(30));
        assert!(a.end(LeaseEnd::Exited).is_none());
        assert_eq!(a.watch.settle(Duration::ZERO), None);
        Ok(())
    }
}
