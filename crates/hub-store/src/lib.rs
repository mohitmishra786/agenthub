//! SQLite hot index and immutable, verified cold archive.
mod activity;
pub use activity::Activity;
mod archive;
mod spans;
use anyhow::{Result, ensure};
use hub_redact::{Scrubbed, scrub};
use hub_schema::{atomic_write, now, private_dir};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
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
impl Store {
    pub fn open(home: &Path) -> Result<Self> {
        private_dir(home)?;
        let maintenance = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(home.join("maintenance.lock"))?;
        maintenance.lock_shared()?;
        let blobs = home.join("blobs");
        private_dir(&blobs)?;
        private_dir(&blobs.join("dicts"))?;
        let p = home.join("state.db");
        if p.try_exists()? {
            ensure!(p.symlink_metadata()?.is_file(), "invalid database path");
        }
        let f = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&p)?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        let db = Connection::open(p)?;
        db.busy_timeout(Duration::from_secs(3))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA cache_size=-2048;")?;
        if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 0 {
            db.execute_batch(include_str!("schema.sql"))?;
        }
        let version = db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?;
        ensure!(version <= 3, "database was created by a newer version");
        if version < 2 {
            db.execute_batch(include_str!("v2.sql"))?;
        }
        if version < 3 {
            db.execute_batch(include_str!("v3.sql"))?;
        }
        Ok(Self {
            db,
            blobs,
            maintenance,
        })
    }
    pub fn put(&self, body: &Scrubbed) -> Result<String> {
        let bytes = body.as_bytes();
        let id = hash(bytes);
        let path = self.blobs.join(&id);
        if !path.try_exists()? {
            atomic_write(&path, &self.encode(bytes)?)?;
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
        let tx = self.db.unchecked_transaction()?;
        let inserted=tx.execute("INSERT OR IGNORE INTO records(source,off,origin,session,tin,tout,blob,hits,ts)
            SELECT ?,?,?,?,?,?,?,?,? WHERE NOT EXISTS (SELECT 1 FROM activities WHERE activity_key=?)",
            params![rec.source,rec.offset,rec.origin,rec.session,rec.tokens_in,rec.tokens_out,id,serde_json::to_string(&rec.payload.hits)?,now(),activity.as_ref().map(|a|a.key)])?;
        if inserted > 0 {
            let row_id = tx.last_insert_rowid();
            if let Some(a) = &activity {
                tx.execute("INSERT INTO activities(record_id,activity_key,parent_session,turn_id,state) VALUES(?,?,?,?,?)",params![row_id,a.key,a.parent_session,a.turn_id,a.state])?;
            }
            if rec.source == "otlp/traces" {
                spans::index(&tx, row_id, rec.payload)?;
            }
            let text = rec.payload.as_str();
            tx.execute(
                "INSERT INTO search(rowid,body) VALUES (?,?)",
                params![row_id, format!("{} {}", text, terms(text))],
            )?;
        }
        activity::advance(
            &tx,
            rec.source,
            rec.offset,
            activity.map(|a| (a.line, rec.session)),
        )?;
        tx.commit()?;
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
            json!({"by_source":rows,"span_count":self.db.query_row("SELECT count(*) FROM spans",[],|r|r.get::<_,i64>(0))?,"dropped":self.db.query_row("SELECT n FROM drops",[],|r|r.get::<_,i64>(0))?}),
        )
    }
    pub fn search(&self, text: &str, limit: usize) -> Result<Vec<Value>> {
        let q = query(scrub(text).as_str());
        if q.is_empty() {
            return Ok(vec![]);
        }
        let mut s=self.db.prepare("SELECT session,origin,blob,ts FROM search JOIN records ON records.id=search.rowid WHERE search MATCH ? ORDER BY rank LIMIT ?")?;
        Ok(s.query_map(params![q,limit.min(100) as i64],|r|Ok(json!({"session":r.get::<_,String>(0)?,"origin":r.get::<_,String>(1)?,"blob":r.get::<_,String>(2)?,"timestamp":r.get::<_,i64>(3)?})))?.collect::<rusqlite::Result<_>>()?)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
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
