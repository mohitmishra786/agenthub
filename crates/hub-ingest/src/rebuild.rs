//! Reads the logs of all harnesses again, for the trace index and the tables behind
//! `ah telemetry`. Archived records are neither read nor changed.
use crate::{
    facts::Recorder,
    history,
    tail::{Size, collect, read_complete},
};
use anyhow::Result;
use hub_adapters::{
    discovery,
    events::{self, Event},
    opencode, session_of,
};
use hub_redact::{clean, identity};
use hub_schema::{Config, HarnessKind};
use hub_store::Store;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    io::{BufRead, BufReader},
    path::Path,
    time::{Duration, SystemTime},
};

/// Sessions to include: those in the archive, and all rows after `since`.
struct Scope {
    archived: HashSet<String>,
    since: Option<i64>,
}
impl Scope {
    fn covers(&self, session: &str, time: Option<i64>) -> bool {
        self.archived.contains(session)
            || self
                .since
                .is_some_and(|since| time.is_some_and(|t| t >= since))
    }
}
struct Reader<'a> {
    db: &'a Store,
    kind: HarnessKind,
    scope: Scope,
    recorder: Recorder<'a>,
    session: String,
    /// Not every row has a time. It is that of the row before.
    time: Option<i64>,
    /// The login of a session of which no other row was seen yet.
    login: Vec<Event>,
    done: HashSet<String>,
    rows: u64,
}
impl Reader<'_> {
    fn row(&mut self, row: &Value) -> Result<()> {
        if self.kind == HarnessKind::OpenCode {
            self.session = identity(row["session_id"].as_str().unwrap_or_default());
        } else {
            let session = session_of(self.kind, row);
            if !session.is_empty() {
                self.session = clean(&session);
            }
        }
        self.time = events::time(self.kind, row).or(self.time);
        // The context counts in any case.
        let mut found = events::read(self.kind, row, &mut self.recorder.context);
        if self.session.is_empty() || !self.scope.covers(&self.session, self.time) {
            self.login
                .extend(found.into_iter().filter(|e| matches!(e, Event::Login(_))));
            return Ok(());
        }
        found.append(&mut self.login);
        if !self.done.contains(&self.session) {
            // Edges of older hooks can have the wrong repository or a masked path.
            self.db.db.execute(
                "DELETE FROM edges WHERE session=? AND (path LIKE '/%' OR path LIKE '%[REDACTED]%')",
                [&self.session],
            )?;
            self.done.insert(self.session.clone());
        }
        self.rows += 1;
        self.recorder.events(&self.session, self.time, found)?;
        self.recorder.signals(&self.session, row, None)
    }
    fn lines(&mut self, mut input: Box<dyn BufRead>) -> Result<()> {
        let mut bytes = vec![];
        let mut open = true;
        while open {
            let db = self.db;
            open = db.batch(|| {
                let start = std::time::Instant::now();
                while start.elapsed() < Duration::from_millis(100) {
                    let Some((_, size)) = read_complete(&mut input, &mut bytes)? else {
                        return Ok(false);
                    };
                    if size != Size::Rejected
                        && let Ok(row) = serde_json::from_slice::<Value>(&bytes)
                    {
                        self.row(&row)?;
                    }
                }
                self.recorder.flush()?;
                Ok(true)
            })?;
            db.batch(|| self.recorder.flush())?;
        }
        Ok(())
    }
    fn file(&mut self, path: &Path) -> Result<()> {
        self.recorder.context = Default::default();
        self.session.clear();
        (self.time, self.login) = (None, vec![]);
        let extension = |p: &Path| p.extension().map(|e| e.to_os_string()).unwrap_or_default();
        let db = self.db;
        if self.kind == HarnessKind::OpenCode {
            let Some(snapshot) = opencode::Snapshot::open(path)? else {
                return Ok(());
            };
            let mut at = 0;
            while let Some(last) = db.batch(|| {
                snapshot.read(at, i64::MAX, (0, 0), |_, event| {
                    if let opencode::Event::Complete { text, folder, .. } = event {
                        self.recorder.context.cwd = folder;
                        self.row(&serde_json::from_str(&text)?)?;
                    }
                    Ok(())
                })
            })? {
                at = last;
            }
            return Ok(());
        }
        let file = fs::File::open(path)?;
        if extension(path) == "zst" {
            return self.lines(Box::new(BufReader::new(zstd::Decoder::new(file)?)));
        }
        if extension(&history::logical(path)?) != "json" {
            return self.lines(Box::new(BufReader::new(file)));
        }
        if file.metadata()?.len() >= 32 * 1024 * 1024 {
            return Ok(());
        }
        let v: Value = serde_json::from_reader(BufReader::new(file))?;
        let id = v["sessionId"].as_str().or_else(|| v["session_id"].as_str());
        self.session = clean(id.unwrap_or_default());
        db.batch(|| {
            v["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .try_for_each(|m| self.row(m))
        })
    }
}
/// Reads the sessions in the archive again, and with `days` everything since then.
pub fn run(cfg: &Config, days: Option<u32>) -> Result<Value> {
    let db = Store::open(&cfg.home)?;
    let since = days.map(|d| hub_store::millis() - i64::from(d) * 86_400_000);
    let mut report = json!({});
    for kind in discovery::HARNESSES {
        let mut files = vec![];
        for root in discovery::roots(cfg, kind) {
            if root.try_exists()? {
                collect(kind, &root, cfg, 0, &mut files)?;
            }
        }
        let archived: HashSet<String> = db
            .db
            .prepare("SELECT DISTINCT session FROM records WHERE origin=?")?
            .query_map([kind.name()], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        if archived.is_empty() {
            // Then only new files can matter.
            let start = since
                .map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms.max(0).unsigned_abs()));
            files.retain(|(modified, ..)| start.is_some_and(|start| *modified >= start));
        }
        let mut reader = Reader {
            db: &db,
            kind,
            scope: Scope { archived, since },
            recorder: Recorder::new(&db, kind),
            session: String::new(),
            time: None,
            login: vec![],
            done: HashSet::new(),
            rows: 0,
        };
        let (total, mut failed) = (files.len(), 0);
        for (_, path, _) in files {
            if reader.file(&path).is_err() {
                failed += 1;
            }
        }
        report[kind.name()] = json!({"files":total,"unreadable":failed,
            "sessions":reader.done.len(),"rows":reader.rows,"edits":reader.recorder.edges});
    }
    let index = db.db.query_row(
        "SELECT count(*),count(DISTINCT repo||':'||path),count(DISTINCT session) FROM edges",
        [],
        |r| {
            Ok(json!({"edges":r.get::<_,i64>(0)?,"files":r.get::<_,i64>(1)?,"sessions":r.get::<_,i64>(2)?}))
        },
    )?;
    Ok(json!({"read":report,"index":index}))
}
