//! SQLite hot index and immutable, verified cold archive.
mod activity;
pub use activity::Activity;
mod archive;
pub use archive::Upkeep;
mod excerpt;
mod facts;
pub use facts::{ModelUsage, Run, RunEnd, ToolCall, millis};
mod pack;
mod search;
pub use search::{ORIGINS, Scope};
mod signals;
pub use signals::{Kind, Limits, Seen, Session, Signal, Summary};
mod space;
mod spans;
use anyhow::{Context, Result, ensure};
use hub_redact::{Scrubbed, scrub};
use hub_schema::{atomic_write, now, private_dir};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    fs,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub use rusqlite;
pub struct Store {
    maintenance: fs::File,
    pub db: Connection,
    pub blobs: PathBuf,
    batching: Cell<bool>,
    unsynced: Cell<bool>,
    unpacked: RefCell<pack::Cache>,
    #[cfg(test)]
    crash: Cell<&'static str>,
}
pub fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}
pub fn terms(s: &str) -> String {
    let mut out = String::new();
    let mut lower = false;
    for ch in s.chars() {
        if lower && ch.is_uppercase() {
            out.push(' ')
        }
        lower = ch.is_lowercase();
        out.push(if ch.is_alphanumeric() { ch } else { ' ' });
    }
    out
}
pub fn query(s: &str) -> String {
    terms(s)
        .split_whitespace()
        .take(32)
        .map(|w| format!("\"{w}\""))
        .collect::<Vec<_>>()
        .join(" AND ")
}
pub struct Record<'a> {
    pub source: &'a str,
    pub offset: i64,
    pub origin: &'a str,
    pub session: &'a str,
    pub tokens_in: i64,
    pub tokens_out: i64,
    /// Input and output tokens that another source already counts.
    pub observed: (i64, i64),
    /// The payload is only an excerpt of the original.
    pub truncated: bool,
    pub payload: &'a Scrubbed,
}
fn lock_file(path: &Path) -> Result<fs::File> {
    Ok(fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)?)
}
/// Version of the database layout.
const VERSION: i64 = 9;
/// Waits a moment for other programs to close the store.
fn alone(maintenance: &fs::File) -> Result<()> {
    let start = std::time::Instant::now();
    while maintenance.try_lock().is_err() {
        ensure!(
            start.elapsed() < Duration::from_secs(5),
            "the archive needs an upgrade: first stop the daemon and all sessions of the older version"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}
/// Longest wait for other programs that write.
const PATIENCE: Duration = Duration::from_secs(15);
/// Waits for the write lock with short steps. The steps of `busy_timeout` grow to 100 ms
/// and miss the gaps between the batches of a busy daemon again and again.
fn wait_for_others(db: &mut Connection) -> rusqlite::Result<()> {
    thread_local!(static SINCE: Cell<Option<Instant>> = const { Cell::new(None) });
    db.busy_handler(Some(|attempt| {
        if attempt == 0 {
            SINCE.set(Some(Instant::now()));
        }
        std::thread::sleep(Duration::from_millis(if attempt < 10 { 1 } else { 4 }));
        SINCE.get().is_some_and(|t| t.elapsed() < PATIENCE)
    }))
}
impl Store {
    /// Whether the store has the layout of this version, without changing it.
    pub fn current(home: &Path) -> Result<bool> {
        let mut db = Connection::open_with_flags(
            home.join("state.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        wait_for_others(&mut db)?;
        Ok(db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == VERSION)
    }
    pub fn open(home: &Path) -> Result<Self> {
        private_dir(home)?;
        // Creating or upgrading the database takes several steps, and SQLite does
        // not wait for the switch to WAL. Let one opener at a time through.
        let setup = lock_file(&home.join("setup.lock"))?;
        setup.lock()?;
        let maintenance = lock_file(&home.join("maintenance.lock"))?;
        maintenance.lock_shared()?;
        let blobs = home.join("blobs");
        private_dir(&blobs)?;
        private_dir(&blobs.join("dicts"))?;
        let p = home.join("state.db");
        // Closing any handle to the database drops the POSIX locks that SQLite holds
        // on it in this process. Only open it here while nobody else can use it.
        match p.symlink_metadata() {
            Ok(meta) => {
                ensure!(meta.is_file(), "invalid database path");
                fs::set_permissions(&p, fs::Permissions::from_mode(0o600))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&p)?;
            }
            Err(e) => return Err(e.into()),
        }
        let mut db = Connection::open(p)?;
        wait_for_others(&mut db)?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA cache_size=-1024;")?;
        if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 0 {
            db.execute_batch(include_str!("schema.sql"))?;
        }
        let version = db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?;
        ensure!(
            version <= VERSION,
            "database was created by a newer version"
        );
        if (1..VERSION).contains(&version) {
            // Programs of an older version that still run cannot read a new one.
            alone(&maintenance)?;
        }
        if version < 2 {
            db.execute_batch(include_str!("v2.sql"))?;
        }
        if version < 3 {
            db.execute_batch(include_str!("v3.sql"))?;
        }
        if version < 5 {
            db.execute_batch(include_str!("v5.sql"))?;
        }
        search::initialize(&db, home)?;
        if version < 7 {
            db.execute_batch(include_str!("v7.sql"))?;
        }
        if version < 8 {
            db.execute_batch(include_str!("v8.sql"))?;
        }
        if version < 9 {
            db.execute_batch(include_str!("v9.sql"))?;
        }
        signals::initialize(&db)?;
        maintenance.lock_shared()?;
        Ok(Self {
            db,
            blobs,
            maintenance,
            batching: Cell::new(false),
            unsynced: Cell::new(false),
            unpacked: RefCell::default(),
            #[cfg(test)]
            crash: Cell::new(""),
        })
    }
    /// Commit many records at once. A full flush per record limits a backlog to
    /// about 150 records per second on Apple SSDs. Each blob still reaches the
    /// drive before the commit that references it, and an error rolls back all.
    pub fn batch<T>(&self, run: impl FnOnce() -> Result<T>) -> Result<T> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let start = Instant::now();
        self.unsynced.set(false);
        self.batching.set(true);
        let result = run();
        self.batching.set(false);
        let value = result?;
        if self.unsynced.get() {
            // A full sync of the directory also flushes the drive's write cache.
            fs::File::open(&self.blobs)?.sync_all()?;
        }
        tx.commit()?;
        // Let others write between long batches.
        let held = start.elapsed();
        if held > Duration::from_millis(20) {
            std::thread::sleep((held / 8).min(Duration::from_millis(25)));
        }
        Ok(value)
    }
    fn atomically<T>(&self, run: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        if self.batching.get() {
            return run(&self.db);
        }
        let tx = self.db.unchecked_transaction()?;
        let value = run(&tx)?;
        tx.commit()?;
        Ok(value)
    }
    fn write_blob(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        if !self.batching.get() {
            return atomic_write(path, bytes);
        }
        use std::io::Write;
        let mut f = tempfile::NamedTempFile::new_in(&self.blobs)?;
        f.write_all(bytes)?;
        rustix::fs::fsync(f.as_file())?;
        f.persist(path)?;
        self.unsynced.set(true);
        Ok(())
    }
    pub fn put(&self, body: &Scrubbed) -> Result<String> {
        let bytes = body.as_bytes();
        let id = hash(bytes);
        // Replace a blob damaged by an interrupted batch instead of failing forever.
        let known = match self.loose(&id) {
            Ok(None) => self.packed(&self.db, &id),
            file => file,
        };
        if !known.is_ok_and(|stored| stored.is_some_and(|stored| stored == bytes)) {
            self.write_blob(&self.blobs.join(&id), &self.encode(bytes)?)?;
        }
        ensure!(self.get(&id)? == bytes, "archive verification failed");
        Ok(id)
    }
    /// Reads a blob that is a file of its own.
    fn loose(&self, id: &str) -> Result<Option<Vec<u8>>> {
        ensure!(
            id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid blob id"
        );
        let file = match fs::read(self.blobs.join(id)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            file => file?,
        };
        let data = self.decode(&file)?;
        ensure!(hash(&data) == id, "corrupt archive");
        Ok(Some(data))
    }
    pub fn get(&self, id: &str) -> Result<Vec<u8>> {
        let file = self.loose(id);
        if let Ok(Some(data)) = file {
            return Ok(data);
        }
        if let Some(data) = self.packed(&self.db, id)? {
            return Ok(data);
        }
        file?;
        // It may have been packed after a query began that is still open here.
        let mut db = Connection::open_with_flags(
            self.blobs.with_file_name("state.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        wait_for_others(&mut db)?;
        self.packed(&db, id)?.context("missing from the archive")
    }
    pub fn checkpoint(&self, source: &str) -> Result<i64> {
        Ok(self
            .db
            .query_row(
                "SELECT off FROM checkpoints WHERE source=?",
                [source],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_default())
    }
    pub fn append(&self, rec: Record<'_>) -> Result<String> {
        self.append_inner(rec, None)
    }
    fn append_inner(&self, rec: Record<'_>, activity: Option<Activity<'_>>) -> Result<String> {
        let id = self.put(rec.payload)?;
        self.atomically(|tx| {
        let (mut tokens_in, mut tokens_out) = (rec.tokens_in, rec.tokens_out);
        if let Some(key) = activity.as_ref().and_then(|a| a.usage_key)
            && tx.execute("INSERT OR IGNORE INTO usage_seen VALUES(?)", [key])? == 0
        {
            (tokens_in, tokens_out) = (0, 0);
        }
        let inserted=tx.execute("INSERT OR IGNORE INTO records(source,off,origin,session,tin,tout,blob,hits,ts,observed_in,observed_out,truncated)
            SELECT ?,?,?,?,?,?,?,?,?,?,?,? WHERE NOT EXISTS (SELECT 1 FROM activities WHERE activity_key=?)",
            params![rec.source,rec.offset,rec.origin,rec.session,tokens_in,tokens_out,id,serde_json::to_string(&rec.payload.hits)?,now(),rec.observed.0,rec.observed.1,rec.truncated,activity.as_ref().map(|a|a.key)])?;
        if inserted > 0 {
            let row_id = tx.last_insert_rowid();
            if let Some(a) = &activity {
                tx.execute("INSERT INTO activities(record_id,activity_key,parent_session,turn_id,state) VALUES(?,?,?,?,?)",params![row_id,a.key,a.parent_session,a.turn_id,a.state])?;
            }
            if rec.source == "otlp/traces" {
                spans::index(tx, row_id, rec.payload)?;
            }
            let (text,expanded) = excerpt::project(rec.payload.as_str());
            tx.execute(
                "INSERT INTO search(rowid,body,expanded) VALUES (?,?,?)",
                params![row_id, text, expanded],
            )?;
        }
        activity::advance(
            tx,
            rec.source,
            rec.offset,
            activity.as_ref().map(|a| (a.line, rec.session)),
        )
        })?;
        Ok(id)
    }
    pub fn cache(&self, key: &str, body: &Scrubbed, ttl: u64) -> Result<String> {
        let id = self.put(body)?;
        self.db.execute(
            "INSERT OR REPLACE INTO cache VALUES(?,?,?)",
            params![
                hash(key.as_bytes()),
                id,
                now().saturating_add(i64::try_from(ttl)?)
            ],
        )?;
        Ok(id)
    }
    pub fn cached(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let id: Option<String> = self
            .db
            .query_row(
                "SELECT blob FROM cache WHERE key=? AND expires>?",
                params![hash(key.as_bytes()), now()],
                |r| r.get(0),
            )
            .optional()?;
        id.map(|h| self.get(&h)).transpose()
    }
    pub fn stats(&self) -> Result<Value> {
        let mut s=self.db.prepare("SELECT origin,count(*),sum(tin),sum(tout),sum(observed_in),sum(observed_out),sum(truncated) FROM records GROUP BY origin ORDER BY origin")?;
        let rows=s.query_map([],|r|{
            let mut row=json!({"origin":r.get::<_,String>(0)?,"records":r.get::<_,i64>(1)?,"tokens_in":r.get::<_,i64>(2)?,"tokens_out":r.get::<_,i64>(3)?});
            for (i,key) in [(4,"observed_tokens_in"),(5,"observed_tokens_out"),(6,"truncated")] {
                let n:i64=r.get(i)?;
                if n>0 {row[key]=json!(n)}
            }
            Ok(row)
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(
            json!({"storage":space::report(&self.db,self.blobs.parent().unwrap())?,"by_source":rows,"span_count":self.db.query_row("SELECT count(*) FROM spans",[],|r|r.get::<_,i64>(0))?,"dropped":self.db.query_row("SELECT n FROM drops",[],|r|r.get::<_,i64>(0))?}),
        )
    }
}
/// Turns a database without packed blobs back into one of version 7.
#[cfg(test)]
const UNDO_V8: &str = "DROP TABLE tool_calls; DROP TABLE model_usage; DROP TABLE session_info;
    DROP TABLE runs; DROP TABLE timings; DROP TABLE edges;
    ALTER TABLE log_positions DROP COLUMN cwd; ALTER TABLE log_positions DROP COLUMN model;
    DROP TABLE pack_frames; DROP TABLE packed; DROP TABLE pack_cursor;
    ALTER TABLE records DROP COLUMN truncated; ALTER TABLE records DROP COLUMN observed_in;
    ALTER TABLE records DROP COLUMN observed_out; ALTER TABLE cards DROP COLUMN project;
    PRAGMA user_version=7;";
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn upgrade_keeps_every_record_and_needs_the_store_alone() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let mut ids = vec![];
        for i in 0..50 {
            ids.push(db.append(Record {
                source: "log",
                offset: i,
                origin: "claude",
                session: "s",
                tokens_in: 3,
                tokens_out: 2,
                observed: (0, 0),
                truncated: false,
                payload: &scrub(&format!("{{\"n\":{i}}}")),
            })?);
        }
        let export = |db: &Store| -> Result<Vec<u8>> {
            let mut out = vec![];
            db.export(&mut out, true)?;
            Ok(out)
        };
        let before = export(&db)?;
        db.db.execute_batch(UNDO_V8)?;
        drop(db);
        let columns = |db: &Connection| -> Result<i64> {
            Ok(db.query_row(
                "SELECT count(*) FROM pragma_table_info('records')",
                [],
                |r| r.get(0),
            )?)
        };
        // A program of the older version keeps its lock for as long as it runs.
        let old = lock_file(&t.path().join("maintenance.lock"))?;
        old.lock_shared()?;
        assert!(Store::open(t.path()).is_err());
        assert_eq!(columns(&Connection::open(t.path().join("state.db"))?)?, 10);
        drop(old);
        let mut db = Store::open(t.path())?;
        assert_eq!(columns(&db.db)?, 13);
        assert_eq!(export(&db)?, before);
        db.maintain(Upkeep {
            pack: true,
            ..Default::default()
        })?;
        assert_eq!(export(&db)?, before);
        assert_eq!(db.stats()?["by_source"][0]["tokens_in"], 150);
        Ok(())
    }
    #[test]
    fn concurrent_first_opens_share_one_setup() -> Result<()> {
        for _ in 0..20 {
            let tmp = tempfile::tempdir()?;
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|scope| -> Result<()> {
                let opens: Vec<_> = (0..8)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            Store::open(tmp.path()).map(drop)
                        })
                    })
                    .collect();
                opens.into_iter().try_for_each(|open| open.join().unwrap())
            })?;
            let db = Store::open(tmp.path())?;
            let version: i64 = db.db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            assert_eq!(version, VERSION);
        }
        Ok(())
    }
    #[test]
    fn batch_is_atomic_and_repairs_blobs() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let body = scrub("batched evidence");
        let add = |offset| {
            db.append(Record {
                source: "log",
                offset,
                origin: "claude",
                session: "s",
                tokens_in: 1,
                tokens_out: 1,
                observed: (0, 0),
                truncated: false,
                payload: &body,
            })
        };
        let failed: Result<()> = db.batch(|| {
            add(1)?;
            anyhow::bail!("interrupted")
        });
        assert!(failed.is_err());
        assert_eq!(db.checkpoint("log")?, 0);
        assert_eq!(db.stats()?["by_source"], json!([]));
        fs::write(db.blobs.join(hash(body.as_bytes())), b"torn")?;
        let id = db.batch(|| {
            add(1)?;
            add(2)
        })?;
        assert_eq!(db.get(&id)?, body.as_bytes());
        assert_eq!(db.stats()?["by_source"][0]["records"], 2);
        assert_eq!(
            db.blobs.join(&id).metadata()?.permissions().mode() & 0o777,
            0o600
        );
        Ok(())
    }
    #[test]
    fn archive_and_index() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let body = scrub("src/fooBar/my_func.rs password=neverstore");
        let id = db.append(Record {
            source: "log",
            offset: 45,
            origin: "claude",
            session: "s",
            tokens_in: 5,
            tokens_out: 7,
            observed: (0, 0),
            truncated: false,
            payload: &body,
        })?;
        assert_eq!(db.checkpoint("log")?, 45);
        assert_eq!(db.get(&id)?, body.as_bytes());
        assert_eq!(db.search("bar my func", 10)?.len(), 1);
        assert_eq!(db.stats()?["by_source"][0]["tokens_out"], 7);
        assert_eq!(
            db.blobs.join(&id).metadata()?.permissions().mode() & 0o777,
            0o600
        );
        db.cache("url", &body, 0)?;
        assert!(db.cached("url")?.is_none());
        fs::write(db.blobs.join(&id), b"bad")?;
        assert!(db.get(&id).is_err());
        assert!(db.get("../state.db").is_err());
        drop(db);
        assert!(
            !String::from_utf8_lossy(&fs::read(t.path().join("state.db"))?).contains("neverstore")
        );
        Ok(())
    }
}
