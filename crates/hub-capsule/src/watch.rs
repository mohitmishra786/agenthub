//! The callback never blocks enforcement. A supervisor outcome also triggers
//! recovery if the bounded notification queue was full.
use crate::{lease::Stop, snapshot};
use hub_store::Store;
use memcage_core::{LeaseHandle, PressureLevel, WatchdogCallback};
use memcage_watchdog::supervisor::EndReason;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::mpsc;

#[derive(Clone)]
pub struct Watch(Arc<Inner>);
struct Inner {
    home: PathBuf,
    context: Mutex<(PathBuf, String, String)>,
    stop: OnceLock<Stop>,
    saved: Mutex<Option<String>>,
    pending: AtomicBool,
    events: mpsc::UnboundedSender<(String, String)>,
}
impl Watch {
    pub fn new(
        home: PathBuf,
        session: String,
        goal: String,
        events: mpsc::UnboundedSender<(String, String)>,
    ) -> anyhow::Result<Self> {
        Ok(Self(Arc::new(Inner {
            home,
            context: Mutex::new((std::env::current_dir()?, session, goal)),
            stop: OnceLock::new(),
            saved: Mutex::new(None),
            pending: AtomicBool::new(false),
            events,
        })))
    }
    pub fn root(&self, root: PathBuf) {
        self.0.context.lock().unwrap().0 = root;
    }
    pub fn context(&self, root: PathBuf, session: String, goal: String) {
        *self.0.context.lock().unwrap() = (root, session, goal);
    }
    pub(crate) fn connect(&self, stop: Stop) {
        let _ = self.0.stop.set(stop);
    }
    // A collector error or enforced stop can race (or replace) notification delivery.
    pub(crate) fn finish(&self, reason: Option<EndReason>) {
        if matches!(reason, None | Some(EndReason::Enforced(_))) {
            self.save(true);
        }
    }
    fn save(&self, partial: bool) {
        let mut saved = self.0.saved.lock().unwrap();
        if saved.is_some() {
            return;
        }
        let (root, session, goal) = self.0.context.lock().unwrap().clone();
        match Store::open(&self.0.home)
            .and_then(|db| snapshot(&db, &root, &session, &goal, partial))
        {
            Ok(id) => {
                *saved = Some(id.clone());
                if let Some(stop) = self.0.stop.get() {
                    stop.request();
                    let _ = self.0.events.send((stop.id.clone(), id));
                }
            }
            Err(_) => eprintln!("watchdog capsule persistence failed"),
        }
    }
    fn notify(&self, partial: bool) {
        if self.0.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let task = self.clone();
        if std::thread::Builder::new()
            .name("hub-capsule".into())
            .spawn(move || {
                task.save(partial);
                task.0.pending.store(false, Ordering::Release);
            })
            .is_err()
        {
            self.0.pending.store(false, Ordering::Release);
        }
    }
}
impl WatchdogCallback for Watch {
    fn on_pressure(&self, p: PressureLevel) {
        if p != PressureLevel::Normal {
            self.notify(p == PressureLevel::Critical)
        }
    }
    fn on_soft_limit(&self, _: &LeaseHandle) {
        self.notify(false)
    }
    fn on_hard_limit(&self, _: &LeaseHandle, _: u64) {
        self.notify(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn enforced_outcome_recovers_missing_callback() -> anyhow::Result<()> {
        use memcage_watchdog::engine::Cause;
        let dir = tempfile::tempdir()?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let watch = Watch::new(dir.path().into(), "session".into(), "recover".into(), tx)?;
        let (stop, _) = crate::lease::test_stop();
        watch.connect(stop);
        watch.finish(Some(EndReason::Exited));
        assert!(rx.try_recv().is_err());
        watch.finish(Some(EndReason::Enforced(Cause::HardLimit)));
        let (_, id) = rx.try_recv()?;
        let db = Store::open(dir.path())?;
        assert_eq!(crate::read(&db, &id)?.goal, "recover");
        assert!(
            db.db
                .query_row("SELECT partial FROM capsules", [], |r| r.get::<_, bool>(0))?
        );
        Ok(())
    }
    #[test]
    fn pressure_delivery() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let watch = Watch::new(dir.path().into(), "session".into(), "test".into(), tx)?;
        let (stop, stopped) = super::super::lease::test_stop();
        watch.connect(stop);
        watch.on_pressure(PressureLevel::Normal);
        assert!(rx.try_recv().is_err());
        watch.on_pressure(PressureLevel::Critical);
        stopped.recv_timeout(std::time::Duration::from_secs(5))?;
        watch.save(true);
        let (_, id) = rx.try_recv()?;
        assert_eq!(crate::read(&Store::open(dir.path())?, &id)?.goal, "test");
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn limits_commit_capsule_before_stopping() -> anyhow::Result<()> {
        let handle = LeaseHandle {
            lease_id: "test".into(),
            pid: 1,
            pgid: 1,
        };
        for trigger in ["warning", "soft", "hard"] {
            let dir = tempfile::tempdir()?;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let watch = Watch::new(dir.path().into(), "session".into(), trigger.into(), tx)?;
            let (stop, stopped) = crate::lease::test_stop();
            watch.connect(stop);
            match trigger {
                "soft" => watch.on_soft_limit(&handle),
                "hard" => watch.on_hard_limit(&handle, 123),
                _ => watch.on_pressure(PressureLevel::Warning),
            }
            stopped.recv_timeout(std::time::Duration::from_secs(5))?;
            let db = Store::open(dir.path())?;
            let partial: bool = db
                .db
                .query_row("SELECT partial FROM capsules", [], |r| r.get(0))?;
            assert_eq!(partial, trigger == "hard");
            watch.save(true);
            let (_, id) = rx.try_recv()?;
            assert_eq!(crate::read(&db, &id)?.goal, trigger);
            assert!(rx.try_recv().is_err());
        }
        Ok(())
    }
}
