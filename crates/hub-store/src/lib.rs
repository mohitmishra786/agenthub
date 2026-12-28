//! SQLite hot index and immutable, verified cold archive.
mod activity;
pub use activity::Activity;
mod archive;
mod excerpt;
mod search;
mod space;
mod spans;
use anyhow::{Result, ensure};
use hub_redact::{Scrubbed, scrub};
use hub_schema::{atomic_write, now, private_dir};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    fs,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

pub use rusqlite;
pub struct Store {
    maintenance: fs::File,
    pub db: Connection,
    pub blobs: PathBuf,
    batching: Cell<bool>,
    unsynced: Cell<bool>,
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
impl Store {
    pub fn open(home: &Path) -> Result<Self> {
        private_dir(home)?;
        let maintenance = lock_file(&home.join("maintenance.lock"))?;
        maintenance.lock_shared()?;
        // Creating or upgrading the database takes several steps, and SQLite does
        // not wait for the switch to WAL. Let one opener at a time through.
        let setup = lock_file(&home.join("setup.lock"))?;
        setup.lock()?;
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
        let db = Connection::open(p)?;
        db.busy_timeout(Duration::from_secs(3))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA cache_size=-1024;")?;
        if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 0 {
            db.execute_batch(include_str!("schema.sql"))?;
        }
        let version = db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?;
        ensure!(version <= 7, "database was created by a newer version");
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
        Ok(Self {
            db,
            blobs,
            maintenance,
            batching: Cell::new(false),
            unsynced: Cell::new(false),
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
        let path = self.blobs.join(&id);
        // Replace a blob damaged by an interrupted batch instead of failing forever.
        if !self.get(&id).is_ok_and(|stored| stored == bytes) {
            self.write_blob(&path, &self.encode(bytes)?)?;
        }
        ensure!(self.get(&id)? == bytes, "archive verification failed");
        Ok(id)
    }
    pub fn get(&self, id: &str) -> Result<Vec<u8>> {
        ensure!(
            id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid blob id"
        );
        let data = self.decode(&fs::read(self.blobs.join(id))?)?;
        ensure!(hash(&data) == id, "corrupt archive");
        Ok(data)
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
        let inserted=tx.execute("INSERT OR IGNORE INTO records(source,off,origin,session,tin,tout,blob,hits,ts)
            SELECT ?,?,?,?,?,?,?,?,? WHERE NOT EXISTS (SELECT 1 FROM activities WHERE activity_key=?)",
            params![rec.source,rec.offset,rec.origin,rec.session,tokens_in,tokens_out,id,serde_json::to_string(&rec.payload.hits)?,now(),activity.as_ref().map(|a|a.key)])?;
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
        let mut s=self.db.prepare("SELECT origin,count(*),sum(tin),sum(tout) FROM records GROUP BY origin ORDER BY origin")?;
        let rows=s.query_map([],|r|Ok(json!({"origin":r.get::<_,String>(0)?,"records":r.get::<_,i64>(1)?,"tokens_in":r.get::<_,i64>(2)?,"tokens_out":r.get::<_,i64>(3)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(
            json!({"storage":space::report(self.blobs.parent().unwrap())?,"by_source":rows,"span_count":self.db.query_row("SELECT count(*) FROM spans",[],|r|r.get::<_,i64>(0))?,"dropped":self.db.query_row("SELECT n FROM drops",[],|r|r.get::<_,i64>(0))?}),
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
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
            assert_eq!(version, 7);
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
