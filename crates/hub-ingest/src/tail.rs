use crate::{facts::Recorder, history};
use anyhow::{Result, ensure};
use hub_adapters::{claude, codex, discovery, gemini, opencode, parse, pruner, shorten, usage_key};
use hub_redact::{clean, identity, scrub};
use hub_schema::{Config, HarnessKind};
use hub_store::{Activity, Record, Store, hash};
use rusqlite::{OptionalExtension, params};
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime},
};

/// Bounds one turn, so that a backlog can neither starve the other harnesses nor
/// hold up a shutdown.
#[derive(Default)]
pub struct Budget<'a> {
    deadline: Option<Instant>,
    stop: Option<&'a AtomicBool>,
}
impl Budget<'_> {
    fn spent(&self) -> bool {
        self.deadline.is_some_and(|t| Instant::now() >= t)
            || self.stop.is_some_and(|s| s.load(Ordering::Acquire))
    }
}
/// Read every log to its end.
pub fn scan(cfg: &Config, dry: bool) -> Result<()> {
    pass(cfg, dry, None, None)?;
    if !dry {
        tidy(cfg, || false)?;
    }
    Ok(())
}

/// Train a dictionary and pack small files until `stop` returns true. Returns
/// whether more files can be packed.
pub(crate) fn tidy(cfg: &Config, stop: impl Fn() -> bool) -> Result<bool> {
    let db = Store::open(&cfg.home)?;
    if db.train().is_err() {
        eprintln!("dictionary training failed, retaining previous codec");
    }
    let packed = db.pack(stop)?;
    // The OTLP writer can keep WAL open after the tailer's connection closes.
    // Only try after a burst. Never queue behind readers or block a writer.
    if cfg
        .home
        .join("state.db-wal")
        .metadata()
        .is_ok_and(|m| m.len() >= 4 * 1024 * 1024)
    {
        db.db.busy_timeout(Duration::ZERO)?;
        let _ = db
            .db
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA shrink_memory;");
    }
    Ok(packed.more)
}
/// Reads the logs of one harness that changed last, as far as the time allows.
pub fn recent(cfg: &Config, db: &Store, kind: HarnessKind, within: Duration) -> Result<()> {
    let mut files = vec![];
    for root in discovery::roots(cfg, kind) {
        if root.try_exists()? {
            let _ = collect(kind, &root, cfg, 0, &mut files);
        }
    }
    files.sort_by_key(|(modified, ..)| std::cmp::Reverse(*modified));
    let budget = Budget {
        deadline: Some(Instant::now() + within),
        stop: None,
    };
    for (_, path, _) in files.iter().take(3) {
        if budget.spent() {
            break;
        }
        // The pass over all logs reports the ones that cannot be read.
        let _ = tail_within(db, kind, path, false, false, &budget);
    }
    Ok(())
}
/// Give each harness one time slice. Return whether all logs were read to the end.
pub fn pass(
    cfg: &Config,
    dry: bool,
    slice: Option<Duration>,
    stop: Option<&AtomicBool>,
) -> Result<bool> {
    let db = Store::open(&cfg.home)?;
    if !dry {
        db.signals_missing()?;
    }
    let mut done = true;
    let mut failed = Ok(());
    for kind in discovery::HARNESSES {
        let budget = Budget {
            deadline: slice.map(|s| Instant::now() + s),
            stop,
        };
        let mut files = vec![];
        for root in discovery::roots(cfg, kind) {
            if root.try_exists()?
                && let Err(e) = collect(kind, &root, cfg, 0, &mut files)
            {
                failed = Err(e);
            }
        }
        if let Err(error) = history::inventory(&db, cfg, kind, &files) {
            failed = Err(error);
            continue;
        }
        // Current sessions come before old ones.
        files.sort_by_key(|(modified, ..)| std::cmp::Reverse(*modified));
        for (_, path, root) in files {
            if budget.spent() {
                done = false;
                break;
            }
            match tail_within(&db, kind, &path, cfg.prune, dry, &budget) {
                Ok(finished) => done &= finished,
                Err(e) if root => failed = Err(e),
                Err(_) => eprintln!("{}: skipped unreadable or invalid log", kind.name()),
            }
        }
    }
    if done && !dry {
        done = backlog(&db, slice, stop)?;
    }
    failed.map(|()| done)
}
/// Takes the signals of sessions that were archived without them. Returns whether
/// none are left.
fn backlog(db: &Store, slice: Option<Duration>, stop: Option<&AtomicBool>) -> Result<bool> {
    let budget = Budget {
        deadline: slice.map(|s| Instant::now() + s),
        stop,
    };
    while let Some(session) = db.signals_pending(None)? {
        // A session is read as a whole, however long that takes.
        if budget.spent() {
            return Ok(false);
        }
        recover(db, &session, stop)?;
    }
    Ok(true)
}
/// Reads the archived records of one session again, for its signals only.
pub fn recover(db: &Store, session: &str, stop: Option<&AtomicBool>) -> Result<()> {
    let mut after = 0;
    let mut facts: Option<Recorder> = None;
    loop {
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Ok(());
        }
        let rows = db.archived(session, after, BATCH_RECORDS)?;
        let Some((last, ..)) = rows.last() else { break };
        after = *last;
        db.batch(|| {
            for (_, origin, blob) in &rows {
                let (Ok(kind), Ok(row)) = (
                    HarnessKind::parse(origin),
                    // A damaged record must not hide the others.
                    db.get(blob)
                        .and_then(|text| Ok(serde_json::from_slice::<Value>(&text)?)),
                ) else {
                    continue;
                };
                let facts = facts.get_or_insert_with(|| Recorder::new(db, kind));
                // The folder of the session is in its rows.
                hub_adapters::events::read(kind, &row, &mut facts.context);
                facts.signals(session, &row, Some(blob))?;
            }
            facts.as_mut().map_or(Ok(()), Recorder::flush)
        })?;
    }
    db.signals_done(session)
}
pub(crate) fn collect(
    kind: HarnessKind,
    path: &Path,
    cfg: &Config,
    depth: u8,
    files: &mut Vec<(SystemTime, PathBuf, bool)>,
) -> Result<()> {
    let m = path.symlink_metadata()?;
    if m.is_dir() && depth < 10 {
        for entry in fs::read_dir(path)?.flatten() {
            if collect(kind, &entry.path(), cfg, depth + 1, files).is_err() {
                eprintln!("{}: skipped unreadable or invalid log", kind.name());
            }
        }
    } else if m.is_file() && discovery::accepts(kind, path, cfg.logs.contains_key(kind.name())) {
        files.push((m.modified()?, path.into(), depth == 0));
    }
    Ok(())
}

struct Log<'a> {
    db: &'a Store,
    kind: HarnessKind,
    source: String,
    file: String,
    session: String,
    parent: Option<String>,
    line: i64,
    facts: Recorder<'a>,
}
impl Log<'_> {
    fn invalid(&self, off: i64, class: &str) -> Result<()> {
        // A stable path fingerprint identifies the file without leaking project names.
        eprintln!(
            "{} file={} line={} class={class}",
            self.kind.name(),
            self.file,
            self.line
        );
        self.db.flag_corrupt(
            &self.source,
            off,
            self.line,
            &self.session,
            &self.file,
            class,
        )
    }
    /// `truncated` tells that the text is only an excerpt of the record.
    fn ingest(&mut self, off: i64, text: &str, truncated: bool) -> Result<()> {
        self.line += 1;
        let payload = scrub(text);
        let v = match serde_json::from_str::<Value>(payload.as_str()) {
            Ok(v) if v.is_object() => v,
            Ok(_) => return self.invalid(off, "not_object"),
            Err(_) => return self.invalid(off, "invalid_json"),
        };
        let u = parse(self.kind, &payload);
        if !u.session.is_empty() {
            self.session = u.session;
        }
        // Redaction masks random-looking IDs, so read them from the original row.
        // Only hashes of these IDs are stored.
        let mut usage = None;
        let raw: Value = serde_json::from_str(text)?;
        if u.input > 0 || u.output > 0 || self.kind == HarnessKind::OpenCode {
            if self.kind == HarnessKind::OpenCode
                && let Some(id) = raw["session_id"].as_str()
            {
                self.session = identity(id);
            }
            usage = usage_key(self.kind, &raw, &self.session).map(|k| hash(k.as_bytes()));
        }
        let mut turn = (None, None);
        let key = match self.kind {
            HarnessKind::Codex => {
                turn = codex::turn(&v);
                if let Some(id) = v["id"]
                    .as_str()
                    .or_else(|| v["event_id"].as_str())
                    .filter(|id| !id.is_empty())
                {
                    format!("codex:{}:{id}", self.session)
                } else {
                    format!("codex:{}:{}", self.file, self.line)
                }
            }
            HarnessKind::GeminiCli => format!("gemini:{}:{}", self.session, gemini::identity(&v)),
            _ => format!("{}:{off}", self.source),
        };
        self.db.append_activity(
            Record {
                source: &self.source,
                offset: off,
                origin: self.kind.name(),
                session: &self.session,
                tokens_in: u.input,
                tokens_out: u.output,
                observed: (0, 0),
                truncated,
                payload: &payload,
            },
            Activity {
                key: &hash(key.as_bytes()),
                line: self.line,
                parent_session: self.parent.as_deref(),
                turn_id: turn.0,
                state: turn.1,
                usage_key: usage.as_deref(),
            },
        )?;
        self.facts
            .row(&self.session, &raw, &hash(payload.as_bytes()))
    }
    /// Keeps the folder and the model for the next rows of this log.
    fn remember(&mut self) -> Result<()> {
        self.facts.flush()?;
        self.db.signals_covered()?;
        // A folder that has to be redacted is not worth keeping.
        let context = &self.facts.context;
        let cwd = context.cwd.as_ref().and_then(|c| c.to_str());
        self.db.db.execute(
            "UPDATE log_positions SET cwd=?,model=? WHERE source=?",
            params![
                cwd.filter(|c| clean(c) == *c),
                clean(&context.model),
                self.source
            ],
        )?;
        Ok(())
    }
    fn opencode(&mut self, id: i64, value: opencode::Event) -> Result<()> {
        match value {
            opencode::Event::Skip => {}
            opencode::Event::Pending => {
                self.db.db.execute(
                    "INSERT OR IGNORE INTO opencode_pending VALUES(?,?)",
                    params![self.source, id],
                )?;
            }
            opencode::Event::Complete {
                text,
                truncated,
                folder,
            } => {
                self.facts.context.cwd = folder;
                self.ingest(id, &text, truncated)?;
                self.db.db.execute(
                    "DELETE FROM opencode_pending WHERE source=? AND off=?",
                    params![self.source, id],
                )?;
            }
        }
        Ok(())
    }
    fn blocked(&self) -> Result<bool> {
        Ok(self.db.db.query_row("SELECT EXISTS(SELECT 1 FROM leases)
            OR EXISTS(SELECT 1 FROM historical WHERE file=?2)
            OR EXISTS(SELECT 1 FROM corruptions WHERE source=?1 OR file=?2)
            OR EXISTS(SELECT 1 FROM records WHERE source=?1 AND truncated)
            OR EXISTS(SELECT 1 FROM turn_states WHERE session IN (SELECT session FROM records WHERE source=?1)
                AND state IN ('incomplete','unknown'))",params![self.source,self.file],|r|r.get(0))?)
    }
    fn prune(&self, p: &Path, meta: &fs::Metadata, dry: bool) -> Result<()> {
        let committed = self.db.checkpoint(&self.source)? as u64;
        if !pruner::eligible(p, meta, committed, false)? || self.blocked()? {
            return Ok(());
        }
        let mut pos = 0i64;
        let mut reader = BufReader::new(fs::File::open(p)?);
        let mut bytes = Vec::new();
        while let Some((n, size)) = read_complete(&mut reader, &mut bytes)? {
            ensure!(size == Size::Whole, "oversized record");
            pos += n as i64;
            let id: String = self.db.db.query_row(
                "SELECT blob FROM records WHERE source=? AND off=?",
                params![self.source, pos],
                |r| r.get(0),
            )?;
            ensure!(
                serde_json::from_slice::<Value>(&bytes)?.is_object()
                    && self.db.get(&id)? == scrub(std::str::from_utf8(&bytes)?).as_bytes(),
                "log changed since archival"
            );
        }
        ensure!(pos as u64 == committed, "partial archive");
        if dry {
            eprintln!("would prune archived source {}", self.source);
        } else {
            // Serialize the final lease check with lease registration.
            let tx = rusqlite::Transaction::new_unchecked(
                &self.db.db,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            if pruner::eligible(p, meta, committed, self.blocked()?)? {
                fs::remove_file(p)?;
            }
            tx.commit()?;
        }
        Ok(())
    }
}

/// Longer records are shortened while they are read.
const MAX_LINE: usize = 4 * 1024 * 1024;
#[derive(PartialEq)]
pub(crate) enum Size {
    Whole,
    Shortened,
    /// Too large, and no JSON that could be shortened.
    Rejected,
}
/// Reads one record with bounded memory. Never commits a partial tail.
pub(crate) fn read_complete(
    reader: &mut dyn BufRead,
    bytes: &mut Vec<u8>,
) -> Result<Option<(usize, Size)>> {
    bytes.clear();
    let n = reader.take(MAX_LINE as u64 + 1).read_until(b'\n', bytes)?;
    if bytes.ends_with(b"\n") {
        return Ok(Some((n, Size::Whole)));
    }
    if n <= MAX_LINE {
        return Ok(None);
    }
    let start = std::mem::take(bytes);
    let Some(line) = shorten::line(&mut start.as_slice().chain(reader))? else {
        return Ok(None);
    };
    let size = if let Some(text) = line.text {
        *bytes = text.into_bytes();
        Size::Shortened
    } else {
        Size::Rejected
    };
    Ok(Some((line.size, size)))
}

// Avoid copying an unchanged vendor DB every time the daemon wakes.
fn database_stamp(path: &Path) -> Result<String> {
    let mut stamp = String::new();
    for suffix in ["", "-wal", "-journal"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        let m = match fs::symlink_metadata(file) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        stamp.push_str(&format!(
            "{suffix}:{}:{}:{}:{}:{}:{}:{}",
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec()
        ));
    }
    Ok(hash(stamp.as_bytes()))
}

/// Reads the folder and the model from the part of a rollout that an older version
/// archived, because the later rows do not repeat them.
fn recall(old: &mut dyn Read, facts: &mut Recorder) -> Result<()> {
    let mut reader = BufReader::new(old);
    let mut bytes = vec![];
    while let Some((_, size)) = read_complete(&mut reader, &mut bytes)? {
        let head = &bytes[..bytes.len().min(256)];
        let names = [&b"\"turn_context\""[..], b"\"session_meta\""];
        if size != Size::Rejected
            && names.iter().any(|n| head.windows(n.len()).any(|w| w == *n))
            && let Ok(row) = serde_json::from_slice(&bytes)
        {
            hub_adapters::events::read(HarnessKind::Codex, &row, &mut facts.context);
        }
    }
    Ok(())
}

/// Limits of one transaction, which blocks other writers while it is open.
const BATCH_RECORDS: usize = 256;
const BATCH_TIME: Duration = Duration::from_millis(100);

pub fn tail(store: &Store, h: HarnessKind, p: &Path, prune: bool, dry: bool) -> Result<()> {
    tail_within(store, h, p, prune, dry, &Budget::default()).map(|_| ())
}
/// Reads what a session wrote since the last pass, so that a handoff has its latest
/// turns also without a daemon. Returns whether its older records had to be read first.
pub fn catch_up(store: &Store, session: &hub_store::Session, within: Duration) -> Result<bool> {
    let slow = store.signals_pending(Some(&session.id))?.is_some();
    if slow {
        recover(store, &session.id, None)?;
    }
    if let (Some(log), Some(source), Ok(kind)) = (
        &session.log,
        &session.source,
        HarnessKind::parse(&session.origin),
    ) && let Ok(meta) = fs::metadata(log)
        && meta.len() > store.checkpoint(source)?.max(0) as u64
    {
        let budget = Budget {
            deadline: Some(Instant::now() + within),
            stop: None,
        };
        // Another program may have deleted or changed the log.
        let _ = tail_within(store, kind, Path::new(log), false, false, &budget);
    }
    Ok(slow)
}
/// Return whether the log was read to its end.
fn tail_within(
    store: &Store,
    h: HarnessKind,
    p: &Path,
    prune: bool,
    dry: bool,
    budget: &Budget,
) -> Result<bool> {
    let mut file = fs::File::open(p)?;
    let meta = file.metadata()?;
    // A rollout keeps its identity when Codex compresses it.
    let packed = p.extension().is_some_and(|e| e == "zst");
    let logical = history::logical(p)?;
    let ext = logical
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    let complete = hash(
        format!(
            "complete:{}:{}:{}:{:?}",
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.modified()?
        )
        .as_bytes(),
    );
    if packed && store.checkpoint(&complete)? > 0 {
        return Ok(true);
    }
    // Retain v1/v2 source identity, including the first complete record prefix.
    let mut prefix = Vec::new();
    if packed {
        BufReader::new(zstd::Decoder::new(&file)?.take(4096)).read_until(b'\n', &mut prefix)?;
        file.rewind()?;
    } else if ext == "jsonl" {
        BufReader::new(file.by_ref().take(4096)).read_until(b'\n', &mut prefix)?;
    }
    let db_key = history::sqlite_key(&meta);
    let mut stamp = String::new();
    let snapshot = if ext == "db" {
        stamp = database_stamp(p)?;
        if store
            .db
            .prepare("SELECT 1 FROM opencode_seen WHERE file=? AND stamp=?")?
            .exists(params![db_key, stamp])?
        {
            return Ok(true);
        }
        let Some(snapshot) = opencode::Snapshot::open(p)? else {
            return Ok(true);
        };
        if snapshot.layout != "message" {
            prefix = snapshot.layout.into();
        }
        Some(snapshot)
    } else {
        None
    };
    let source = hash(
        format!(
            "{}:{}:{}:{:?}",
            h.name(),
            meta.dev(),
            meta.ino(),
            hash(&prefix)
        )
        .as_bytes(),
    );
    let mut offset = store.checkpoint(&source)?;
    if offset == 0
        && ext == "jsonl"
        && let Some((boundary, lines, session, _)) =
            history::boundary(store, &history::fingerprint(&logical, &prefix))?
        && (packed || boundary as u64 <= meta.len())
    {
        store.batch(|| {
            store.db.execute(
                "INSERT OR IGNORE INTO checkpoints VALUES(?,?)",
                params![source, boundary],
            )?;
            store.db.execute(
                "INSERT OR IGNORE INTO log_positions(source,line,session) VALUES(?,?,?)",
                params![source, lines, session],
            )?;
            Ok(())
        })?;
        offset = store.checkpoint(&source)?;
    }
    let position = store
        .db
        .query_row(
            "SELECT line,session,cwd,model FROM log_positions WHERE source=?",
            [&source],
            |r| {
                let cwd: Option<String> = r.get(2)?;
                let model: Option<String> = r.get(3)?;
                Ok((r.get(0)?, r.get(1)?, cwd, model))
            },
        )
        .optional()?;
    let mut facts = Recorder::new(store, h);
    let (line, prior) = if let Some((line, session, cwd, model)) = position {
        facts.context.cwd = cwd.map(Into::into);
        facts.context.model = model.unwrap_or_default();
        (line, session)
    } else {
        let prior = store
            .db
            .query_row(
                "SELECT session FROM records WHERE source=? ORDER BY off DESC LIMIT 1",
                [&source],
                |r| r.get(0),
            )
            .optional()?;
        let mut line = 0;
        if ext == "jsonl" && !packed && offset > 0 {
            file.rewind()?;
            let mut old = BufReader::new(file.by_ref().take(offset as u64));
            while old.skip_until(b'\n')? > 0 {
                line += 1;
            }
        }
        (line, prior.unwrap_or_else(|| source.clone()))
    };
    let mut log = Log {
        db: store,
        kind: h,
        source,
        file: hash(logical.as_os_str().as_encoded_bytes()),
        session: prior,
        parent: if h == HarnessKind::ClaudeCode {
            claude::parent_session(p)
        } else {
            None
        },
        line,
        facts,
    };
    if ext == "jsonl"
        && !packed
        && let Some(path) = p.to_str().filter(|p| clean(p) == *p)
    {
        // Only sessions of their own, and not those of subagents.
        if log.parent.is_none() {
            log.facts.log = Some((path.into(), log.source.clone()));
        }
    }
    if let Some(snapshot) = snapshot {
        let initial =
            history::boundary(store, &db_key)?.map_or((0, 0), |(hi, _, _, cutoff)| (hi, cutoff));
        let pending = store
            .db
            .prepare("SELECT off FROM opencode_pending WHERE source=?")?
            .query_map([&log.source], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in pending {
            store.batch(|| {
                snapshot.read(id - 1, id, (0, 0), |i, v| log.opencode(i, v))?;
                log.remember()
            })?;
        }
        while let Some(last)=store.batch(||{
            let last=snapshot.read(offset,i64::MAX,initial,|i,v|log.opencode(i,v))?;
            if let Some(id)=last {
                store.db.execute("INSERT INTO checkpoints VALUES(?,?) ON CONFLICT(source) DO UPDATE SET off=max(off,excluded.off)",params![log.source,id])?;
            }
            log.remember()?;
            Ok(last)
        })? {
            offset=last;
            if budget.spent(){return Ok(false)}
        }
        if database_stamp(p)? == stamp {
            store.db.execute(
                "INSERT OR REPLACE INTO opencode_seen VALUES(?,?)",
                params![db_key, stamp],
            )?;
        }
        return Ok(true);
    }
    if ext == "json" {
        ensure!(meta.len() < 32 * 1024 * 1024, "session too large");
        let v: Value = serde_json::from_reader(file)?;
        if let Some(id) = v["sessionId"].as_str().or_else(|| v["session_id"].as_str()) {
            log.session = clean(id);
        }
        if let Some(messages) = v["messages"].as_array() {
            if offset == 0
                && let Some((n, _, _, _)) =
                    history::boundary(store, &history::gemini_key(&logical, &v))?
                && n <= messages.len() as i64
            {
                store.db.execute(
                    "INSERT OR IGNORE INTO checkpoints VALUES(?,?)",
                    params![log.source, n],
                )?;
                offset = n;
            }
            store.batch(|| {
                for (i, m) in messages.iter().enumerate().skip(offset as usize) {
                    log.ingest(i as i64 + 1, &m.to_string(), false)?;
                }
                log.remember()
            })?;
        }
        return Ok(true);
    }
    let mut reader: Box<dyn BufRead> = if packed {
        let mut data = BufReader::new(zstd::Decoder::new(file)?);
        std::io::copy(&mut data.by_ref().take(offset as u64), &mut std::io::sink())?;
        Box::new(data)
    } else {
        ensure!(meta.len() >= offset as u64, "log truncated");
        if h == HarnessKind::Codex && offset > 0 && log.facts.context.cwd.is_none() {
            file.rewind()?;
            recall(&mut file.by_ref().take(offset as u64), &mut log.facts)?;
        }
        file.seek(SeekFrom::Start(offset as u64))?;
        Box::new(BufReader::new(file))
    };
    let mut bytes = Vec::new();
    let mut unread = packed || meta.len() > offset as u64;
    while unread {
        unread = store.batch(|| {
            let start = Instant::now();
            for _ in 0..BATCH_RECORDS {
                let Some((n, size)) = read_complete(&mut reader, &mut bytes)? else {
                    log.remember()?;
                    return Ok(false);
                };
                offset += n as i64;
                if size == Size::Rejected {
                    log.line += 1;
                    log.invalid(offset, "oversized")?;
                } else if let Ok(text) = std::str::from_utf8(&bytes) {
                    log.ingest(offset, text, size == Size::Shortened)?;
                } else {
                    log.line += 1;
                    log.invalid(offset, "invalid_utf8")?;
                }
                if start.elapsed() >= BATCH_TIME || budget.spent() {
                    break;
                }
            }
            log.remember()?;
            Ok(true)
        })?;
        if bytes.capacity() > 64 * 1024 {
            bytes = Vec::new();
        }
        if unread && budget.spent() {
            return Ok(false);
        }
    }
    if packed {
        // Skip decompression until the file changes. Compressed logs are never pruned.
        store.db.execute(
            "INSERT OR REPLACE INTO checkpoints(source,off) VALUES(?,1)",
            [&complete],
        )?;
    } else if prune {
        log.prune(p, &meta, dry)?;
    }
    Ok(true)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incremental_and_prune() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let p = dir.path().join("session.jsonl");
        let run = |dry| tail(&store, HarnessKind::ClaudeCode, &p, true, dry);
        fs::write(&p, "{}\n{")?;
        run(false)?;
        run(false)?;
        assert_eq!(store.stats()?["by_source"][0]["records"], 1);
        use std::io::Write;
        let mut f = fs::OpenOptions::new().append(true).open(&p)?;
        f.write_all(b"}\n")?;
        run(false)?;
        assert!(p.exists());
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(700))?;
        drop(f);
        run(true)?;
        assert!(p.exists());
        run(false)?;
        assert!(!p.exists());
        assert_eq!(store.stats()?["by_source"][0]["records"], 2);
        Ok(())
    }
}

#[cfg(test)]
mod archive_tests {
    use super::*;
    #[test]
    fn corrupted_blob_or_lease_prevents_pruning() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let p = dir.path().join("old.jsonl");
        fs::write(&p, "{}\n")?;
        fs::File::options()
            .write(true)
            .open(&p)?
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(700))?;
        let run = || tail(&store, HarnessKind::Codex, &p, true, false);
        store
            .db
            .execute("INSERT INTO leases VALUES('live',1,1,'s')", [])?;
        run()?;
        assert!(p.exists());
        store.db.execute("DELETE FROM leases", [])?;
        fs::write(store.blobs.join(hash(b"{}\n")), b"invalid")?;
        assert!(run().is_err());
        assert!(p.exists());
        Ok(())
    }
    #[test]
    fn sqlite_snapshot_is_read_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Store::open(dir.path())?;
        let p = dir.path().join("opencode.db");
        rusqlite::Connection::open(&p)?.execute_batch("CREATE TABLE message(session_id TEXT,data TEXT); INSERT INTO message VALUES('s','{}');")?;
        let before = fs::read(&p)?;
        for _ in 0..2 {
            tail(&db, HarnessKind::OpenCode, &p, true, false)?;
        }
        assert_eq!(db.stats()?["by_source"][0]["records"], 1);
        assert_eq!(before, fs::read(&p)?);
        Ok(())
    }
}
