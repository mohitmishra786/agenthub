//! A dictionary-compressed frame starts with AHZ1 and the 32-byte BLAKE3
//! digest of its dictionary. Legacy plain frames remain self-contained.
use super::*;
use std::{collections::HashSet, io::Write};
const MAGIC: &[u8] = b"AHZ1";
const LIMIT: usize = 32 * 1024 * 1024;
fn suitable(bytes: &[u8]) -> bool {
    (256..=16384).contains(&bytes.len()) && serde_json::from_slice::<Value>(bytes).is_ok()
}
impl Store {
    fn dict(&self, id: &[u8]) -> Result<Vec<u8>> {
        let name = blake3::Hash::from_slice(id)?.to_hex().to_string();
        let bytes = fs::read(self.blobs.join("dicts").join(&name))?;
        ensure!(hash(&bytes) == name, "archive dictionary corrupt");
        Ok(bytes)
    }
    pub(super) fn encode(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        ensure!(bytes.len() <= LIMIT, "archive payload too large");
        let plain = zstd::bulk::compress(bytes, 3)?;
        if suitable(bytes)
            && let Ok(id) = fs::read(self.blobs.join("dicts/current"))
            && let Ok(dict) = self.dict(&id)
            && let Ok(mut encoder) = zstd::bulk::Compressor::with_dictionary(3, &dict)
            && let Ok(encoded) = encoder.compress(bytes)
            && encoded.len() + 36 < plain.len()
        {
            return Ok([MAGIC, id.as_slice(), encoded.as_slice()].concat());
        }
        Ok(plain)
    }
    pub(super) fn decode(&self, data: &[u8]) -> Result<Vec<u8>> {
        if let Some(body) = data.strip_prefix(MAGIC) {
            ensure!(body.len() > 32, "truncated dictionary frame");
            let dict = self.dict(&body[..32])?;
            return Ok(
                zstd::bulk::Decompressor::with_dictionary(&dict)?.decompress(&body[32..], LIMIT)?
            );
        }
        Ok(zstd::bulk::decompress(data, LIMIT)?)
    }
    /// Validate against samples disjoint from the training set. Account for
    /// the per-frame dictionary reference in the size comparison.
    pub fn train(&self) -> Result<bool> {
        let dir = self.blobs.join("dicts");
        let last = fs::read_to_string(dir.join("cursor"))
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0);
        let count: i64 =
            self.db
                .query_row("SELECT count(*) FROM records WHERE id>?", [last], |r| {
                    r.get(0)
                })?;
        if count < 1000 {
            return Ok(false);
        }
        let mut stmt = self
            .db
            .prepare("SELECT id,blob FROM records WHERE id>? ORDER BY id")?;
        let mut rows = stmt.query([last])?;
        let mut samples = vec![];
        let mut cursor = last;
        while let Some(r) = rows.next()? {
            let bytes = self.get(&r.get::<_, String>(1)?)?;
            if suitable(&bytes) {
                samples.push(bytes)
            }
            if samples.len() == 1000 {
                cursor = r.get(0)?;
                break;
            }
        }
        if samples.len() < 1000 {
            return Ok(false);
        }
        let trained = zstd::dict::from_samples(&samples[..900], 16384)?;
        let mut c = zstd::bulk::Compressor::with_dictionary(3, &trained)?;
        let (mut before, mut after) = (0, 0);
        for bytes in &samples[900..] {
            before += zstd::bulk::compress(bytes, 3)?.len();
            after += 36 + c.compress(bytes)?.len();
        }
        let active = after * 10 <= before * 9;
        if active {
            let id = blake3::hash(&trained);
            atomic_write(&dir.join(id.to_hex().as_str()), &trained)?;
            atomic_write(&dir.join("current"), id.as_bytes())?;
        }
        atomic_write(&dir.join("cursor"), cursor.to_string().as_bytes())?;
        Ok(active)
    }
    pub fn export(&self, mut writer: impl Write, include_blobs: bool) -> Result<()> {
        let mut stmt = self
            .db
            .prepare("SELECT origin,session,tin,tout,ts,blob,hits,activity_key,parent_session,turn_id,state FROM records LEFT JOIN activities ON record_id=id ORDER BY id")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let id = r.get::<_, String>(5)?;
            let mut obj = json!({"origin":r.get::<_,String>(0)?,"session":r.get::<_,String>(1)?,"tokens_in":r.get::<_,i64>(2)?,"tokens_out":r.get::<_,i64>(3)?,"timestamp":r.get::<_,i64>(4)?,"blob_hash":id,"redactions":serde_json::from_str::<Value>(&r.get::<_,String>(6)?)?});
            for key in ["activity_key", "parent_session", "turn_id", "state"] {
                if let Some(value) = r.get::<_, Option<String>>(key)? {
                    obj[key] = Value::String(value);
                }
            }
            if include_blobs {
                obj["body"] = Value::String(String::from_utf8(self.get(&id)?)?)
            }
            writeln!(writer, "{obj}")?;
        }
        Ok(())
    }
    /// Remove only known expired objects. Protect any remaining references,
    /// including those carried by archived handoff capsules.
    pub fn gc(&mut self, days: Option<u32>, dry: bool) -> Result<usize> {
        Ok(self.maintain(days, dry, false)?.0)
    }
    pub fn maintain(
        &mut self,
        days: Option<u32>,
        dry: bool,
        vacuum: bool,
    ) -> Result<(usize, Value)> {
        use anyhow::Context;
        self.maintenance
            .try_lock()
            .context("stop the daemon and active sessions before garbage collection")?;
        let result = (|| {
            let mut report = json!({"requested":vacuum});
            if vacuum {
                report = space::estimate(&self.db, self.blobs.parent().unwrap())?;
                report["requested"] = json!(true);
                if !dry {
                    space::check(&report)?;
                }
            }
            let count = self.collect_expired(days, dry)?;
            if vacuum && !dry {
                space::check(&space::estimate(&self.db, self.blobs.parent().unwrap())?)?;
                self.db
                    .execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
                report["after_bytes"] =
                    space::estimate(&self.db, self.blobs.parent().unwrap())?["database_bytes"]
                        .clone();
            }
            Ok((count, report))
        })();
        self.maintenance.lock_shared()?;
        result
    }
    fn collect_expired(&mut self, days: Option<u32>, dry: bool) -> Result<usize> {
        use rusqlite::TransactionBehavior;
        let mut protected = HashSet::new();
        if self
            .db
            .prepare("SELECT 1 FROM sqlite_master WHERE name='capsules'")?
            .exists([])?
        {
            for row in self
                .db
                .prepare("SELECT id FROM capsules")?
                .query_map([], |r| r.get::<_, String>(0))?
            {
                let id = row?;
                let capsule: hub_schema::HandoffCapsule = serde_json::from_slice(&self.get(&id)?)?;
                protected.insert(id);
                protected.extend(capsule.blob_refs);
            }
        }
        let cutoff = days
            .map(|d| now() - 86400 * i64::from(d))
            .unwrap_or(i64::MIN);
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut candidates = HashSet::new();
        for row in tx
            .prepare(
                "SELECT blob FROM records WHERE ts<? UNION SELECT blob FROM cache WHERE expires<=?",
            )?
            .query_map(params![cutoff, now()], |r| r.get::<_, String>(0))?
        {
            candidates.insert(row?);
        }
        tx.execute(
            "DELETE FROM search WHERE rowid IN (SELECT id FROM records WHERE ts<?)",
            [cutoff],
        )?;
        tx.execute("DELETE FROM records WHERE ts<?", [cutoff])?;
        tx.execute("DELETE FROM cache WHERE expires<=?", [now()])?;
        for row in tx
            .prepare("SELECT blob FROM records UNION SELECT blob FROM cache")?
            .query_map([], |r| r.get::<_, String>(0))?
        {
            candidates.remove(&row?);
        }
        candidates.retain(|id| !protected.contains(id));
        ensure!(
            candidates
                .iter()
                .all(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())),
            "invalid content address"
        );
        if !dry {
            tx.commit()?;
            for id in &candidates {
                let path = self.blobs.join(id);
                if path.try_exists()? {
                    fs::remove_file(path)?;
                }
            }
        }
        Ok(candidates.len())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn export_retention_and_gc() -> Result<()> {
        let t = tempfile::tempdir()?;
        let mut db = Store::open(t.path())?;
        let body = scrub("hello password=secret");
        let id = db.append(Record {
            source: "file",
            offset: 7,
            origin: "gemini",
            session: "s",
            tokens_in: 4,
            tokens_out: 0,
            payload: &body,
        })?;
        for include in [true, false] {
            let mut bytes = vec![];
            db.export(&mut bytes, include)?;
            let line: Value = serde_json::from_slice(&bytes)?;
            assert_eq!(line.get("body").is_some(), include);
            assert!(!line.to_string().contains("secret"));
        }
        db.db.execute("UPDATE records SET ts=0", [])?;
        assert_eq!(db.gc(None, false)?, 0);
        assert_eq!(db.gc(Some(1), true)?, 1);
        db.get(&id)?;
        assert_eq!(db.gc(Some(1), false)?, 1);
        assert!(db.get(&id).is_err());
        Ok(())
    }
    #[test]
    fn dictionary_rotation_reads_old_frames() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let sample = |i| {
            scrub(&json!({"number":i,"documentation":"Structured events contain paths, contextual data, observations, file names, output and trigger details. ".repeat(5),"description":"A predictable example that compresses well using the same dictionary across multiple distinct sessions."}).to_string())
        };
        let id = db.put(&sample(0))?;
        db.db.execute_batch("BEGIN")?;
        for i in 1..=1000 {
            db.db.execute(
                "INSERT INTO records(source,off,origin,session,blob) VALUES('x',?,'abc','t',?)",
                params![i, id],
            )?;
        }
        db.db.execute_batch("COMMIT")?;
        assert!(db.train()?);
        let new = db.put(&sample(42))?;
        assert!(fs::read(db.blobs.join(&new))?.starts_with(MAGIC));
        fs::remove_file(db.blobs.join("dicts/current"))?;
        assert_eq!(db.get(&new)?, sample(42).as_bytes());
        assert_eq!(db.get(&id)?, sample(0).as_bytes());
        Ok(())
    }
}
