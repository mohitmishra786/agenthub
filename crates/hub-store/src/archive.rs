//! A dictionary-compressed frame starts with AHZ1 and the 32-byte BLAKE3
//! digest of its dictionary. Legacy plain frames remain self-contained.
use super::*;
use std::{collections::HashSet, io::Write};
const MAGIC: &[u8] = b"AHZ1";
const LIMIT: usize = 32 * 1024 * 1024;
/// Bounds the memory for training together with the parameters in [`learn`].
const SAMPLE_BYTES: usize = 2 << 20;
/// Trains a dictionary with fixed parameters. The default of zstd tries dozens of
/// them with tables of 2^20 entries, which takes more than 60 MB for any number of
/// samples and compresses real records no better.
fn learn(samples: &[Vec<u8>], size: usize) -> Result<Vec<u8>> {
    use zstd::zstd_safe::zstd_sys::{
        ZDICT_fastCover_params_t, ZDICT_isError, ZDICT_params_t, ZDICT_trainFromBuffer_fastCover,
    };
    let sizes: Vec<usize> = samples.iter().map(Vec::len).collect();
    let text = samples.concat();
    let mut dictionary = vec![0u8; size];
    let parameters = ZDICT_fastCover_params_t {
        k: 1024,
        d: 8,
        f: 18,
        steps: 1,
        nbThreads: 1,
        splitPoint: 1.0,
        accel: 1,
        shrinkDict: 0,
        shrinkDictMaxRegression: 0,
        zParams: ZDICT_params_t {
            compressionLevel: 3,
            notificationLevel: 0,
            dictID: 0,
        },
    };
    // SAFETY: the buffers live for the whole call and have the given lengths. The
    // sizes add up to the length of `text`.
    let written = unsafe {
        ZDICT_trainFromBuffer_fastCover(
            dictionary.as_mut_ptr().cast(),
            dictionary.len(),
            text.as_ptr().cast(),
            sizes.as_ptr(),
            u32::try_from(sizes.len())?,
            parameters,
        )
    };
    // SAFETY: it only inspects the number.
    ensure!(
        unsafe { ZDICT_isError(written) } == 0 && written <= size,
        "dictionary training failed"
    );
    dictionary.truncate(written);
    Ok(dictionary)
}
fn suitable(bytes: &[u8]) -> bool {
    (256..=16384).contains(&bytes.len()) && serde_json::from_slice::<Value>(bytes).is_ok()
}
/// Age at which a file that nothing refers to is deleted.
const UNNAMED: Duration = Duration::from_secs(7 * 86_400);
/// Steps of [`Store::maintain`]. Unused space in packed frames is always reclaimed.
#[derive(Default, Clone, Copy)]
pub struct Upkeep {
    /// Delete records that are older. Expired cache entries are always deleted.
    pub days: Option<u32>,
    /// Only report what would happen.
    pub dry: bool,
    /// Move small blobs into the database.
    pub pack: bool,
    /// Rebuild the database without unused pages.
    pub vacuum: bool,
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
        let mut size = 0;
        let mut cursor = last;
        while let Some(r) = rows.next()? {
            let bytes = self.get(&r.get::<_, String>(1)?)?;
            if suitable(&bytes) {
                size += bytes.len();
                samples.push(bytes)
            }
            if samples.len() == 1000 || size >= SAMPLE_BYTES {
                cursor = r.get(0)?;
                break;
            }
        }
        // Fewer are enough when they are large.
        if samples.len() < 100 || (samples.len() < 1000 && size < SAMPLE_BYTES) {
            return Ok(false);
        }
        let (known, test) = samples.split_at(samples.len() * 9 / 10);
        let trained = learn(known, 16384)?;
        let mut c = zstd::bulk::Compressor::with_dictionary(3, &trained)?;
        let (mut before, mut after) = (0, 0);
        for bytes in test {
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
            .prepare("SELECT origin,session,tin,tout,ts,blob,hits,activity_key,parent_session,turn_id,state,truncated FROM records LEFT JOIN activities ON record_id=id ORDER BY id")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let id = r.get::<_, String>(5)?;
            let mut obj = json!({"origin":r.get::<_,String>(0)?,"session":r.get::<_,String>(1)?,"tokens_in":r.get::<_,i64>(2)?,"tokens_out":r.get::<_,i64>(3)?,"timestamp":r.get::<_,i64>(4)?,"blob_hash":id,"redactions":serde_json::from_str::<Value>(&r.get::<_,String>(6)?)?});
            if r.get::<_, bool>("truncated")? {
                obj["truncated"] = json!(true);
            }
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
    /// Runs the requested steps while nobody else uses the store. Removes only known
    /// expired objects and protects any remaining references, including those
    /// carried by archived handoff capsules.
    ///
    /// With `plan.dry` it only reads, next to a daemon and running agents.
    pub fn maintain(&mut self, plan: Upkeep) -> Result<Value> {
        if plan.dry {
            return self.upkeep(plan);
        }
        self.maintenance
            .try_lock()
            .context("stop the daemon and active sessions before garbage collection")?;
        let result = self.upkeep(plan);
        self.maintenance.lock_shared()?;
        result
    }
    fn upkeep(&mut self, plan: Upkeep) -> Result<Value> {
        let home = self.blobs.parent().unwrap().to_owned();
        let mut report = json!({"vacuum":{"requested":plan.vacuum},"pack":{"requested":plan.pack}});
        if plan.vacuum {
            report["vacuum"] = space::estimate(&self.db, &home)?;
            report["vacuum"]["requested"] = json!(true);
            if !plan.dry {
                space::check(&report["vacuum"])?;
            }
        }
        report["expired"] = json!(self.collect_expired(plan.days, plan.dry)?);
        if plan.pack {
            if plan.dry {
                let loose = space::measure(&self.blobs)?;
                report["pack"]["files"] = json!(loose.files);
                report["pack"]["allocated_bytes"] = json!(loose.allocated);
            } else {
                report["pack"] = self.pack_all()?;
                report["pack"]["requested"] = json!(true);
            }
        }
        if !plan.dry {
            report["pack"]["rewritten_frames"] = json!(self.compact()?);
        }
        if plan.vacuum && !plan.dry {
            space::check(&space::estimate(&self.db, &home)?)?;
            self.db.execute_batch("VACUUM;")?;
        }
        if (plan.vacuum || plan.pack) && !plan.dry {
            self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        }
        if plan.vacuum && !plan.dry {
            report["vacuum"]["after_bytes"] =
                space::estimate(&self.db, &home)?["database_bytes"].clone();
        }
        Ok(report)
    }
    /// Blobs that capsules are or refer to.
    fn protected(&self) -> Result<HashSet<String>> {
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
        Ok(protected)
    }
    fn collect_expired(&mut self, days: Option<u32>, dry: bool) -> Result<usize> {
        use rusqlite::TransactionBehavior;
        let cutoff = days
            .map(|d| now() - 86400 * i64::from(d))
            .unwrap_or(i64::MIN);
        // One view of the database for all queries. Only a real run takes the write lock.
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            if dry {
                TransactionBehavior::Deferred
            } else {
                TransactionBehavior::Immediate
            },
        )?;
        let mut kept = self.protected()?;
        for row in tx
            .prepare(
                "SELECT blob FROM records WHERE ts IS NULL OR ts>=? UNION SELECT blob FROM cache WHERE expires>?",
            )?
            .query_map(params![cutoff, now()], |r| r.get::<_, String>(0))?
        {
            kept.insert(row?);
        }
        let mut candidates = HashSet::new();
        for row in tx
            .prepare(
                "SELECT blob FROM records WHERE ts<? UNION SELECT blob FROM cache WHERE expires<=?",
            )?
            .query_map(params![cutoff, now()], |r| r.get::<_, String>(0))?
        {
            candidates.insert(row?);
        }
        candidates.extend(self.unnamed()?);
        candidates.retain(|id| !kept.contains(id));
        ensure!(
            candidates
                .iter()
                .all(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())),
            "invalid content address"
        );
        if dry {
            return Ok(candidates.len());
        }
        tx.execute(
            "DELETE FROM search WHERE rowid IN (SELECT id FROM records WHERE ts<?)",
            [cutoff],
        )?;
        tx.execute("DELETE FROM records WHERE ts<?", [cutoff])?;
        tx.execute("DELETE FROM cache WHERE expires<=?", [now()])?;
        if days.is_some() {
            facts::expire(&tx, cutoff)?;
        }
        for id in &candidates {
            tx.prepare_cached("DELETE FROM packed WHERE hash=unhex(?)")?
                .execute([id])?;
        }
        tx.commit()?;
        for id in &candidates {
            let path = self.blobs.join(id);
            if path.try_exists()? {
                fs::remove_file(path)?;
            }
        }
        Ok(candidates.len())
    }
    /// Files that were written long ago. Nothing may refer to some of them, such as the
    /// pages that older versions saved for each inspection.
    fn unnamed(&self) -> Result<Vec<String>> {
        let mut found = vec![];
        for entry in fs::read_dir(&self.blobs)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str().filter(|n| n.len() == 64) else {
                continue;
            };
            let old = match entry.metadata() {
                Ok(m) => m.is_file() && m.modified()?.elapsed().is_ok_and(|age| age >= UNNAMED),
                // Packed or deleted meanwhile.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
            if old {
                found.push(id.to_owned());
            }
        }
        Ok(found)
    }
    /// Deletes a blob that nothing refers to. The caller holds the write lock.
    pub fn discard(&self, id: &str) -> Result<()> {
        ensure!(self.batching.get(), "discard needs a batch");
        let used = self.protected()?.contains(id)
            || self
                .db
                .prepare("SELECT 1 FROM records WHERE blob=?1 UNION ALL SELECT 1 FROM cache WHERE blob=?1")?
                .exists([id])?;
        if !used && id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
            match fs::remove_file(self.blobs.join(id)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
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
            observed: (0, 0),
            truncated: false,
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
        let mut gc = |days, dry| -> Result<Value> {
            let plan = Upkeep {
                days,
                dry,
                ..Default::default()
            };
            let expired = db.maintain(plan)?["expired"].take();
            assert_eq!(db.get(&id).is_ok(), dry || days.is_none());
            Ok(expired)
        };
        assert_eq!(gc(None, false)?, 0);
        assert_eq!(gc(Some(1), true)?, 1);
        assert_eq!(gc(Some(1), false)?, 1);
        assert!(db.get(&id).is_err());
        Ok(())
    }
    #[test]
    fn a_preview_needs_no_lock_and_changes_nothing() -> Result<()> {
        let t = tempfile::tempdir()?;
        let mut daemon = Store::open(t.path())?;
        let add = |db: &Store, offset, text: &str| {
            db.append(Record {
                source: "file",
                offset,
                origin: "claude",
                session: "s",
                tokens_in: 0,
                tokens_out: 0,
                observed: (0, 0),
                truncated: false,
                payload: &scrub(text),
            })
        };
        add(&daemon, 1, "old")?;
        daemon.db.execute("UPDATE records SET ts=0", [])?;
        // A page of an inspection that nothing refers to, and a fresh one.
        let page = |text: &str, days: u64| -> Result<String> {
            let id = daemon.put(&scrub(text))?;
            let file = fs::File::options()
                .write(true)
                .open(daemon.blobs.join(&id))?;
            file.set_modified(std::time::SystemTime::now() - Duration::from_secs(days * 86_400))?;
            Ok(id)
        };
        let (stale, fresh) = (page("stale page", 8)?, page("fresh page", 1)?);
        let kept = page("kept page", 9)?;
        daemon.cache("snapshot", &scrub("kept page"), 60)?;

        let mut other = Store::open(t.path())?;
        let plan = Upkeep {
            days: Some(1),
            dry: true,
            pack: true,
            vacuum: true,
        };
        // Also while another program writes.
        daemon.db.execute_batch("BEGIN IMMEDIATE")?;
        assert_eq!(other.maintain(plan)?["expired"], 2);
        daemon.db.execute_batch("COMMIT")?;
        let real = Upkeep { dry: false, ..plan };
        let busy = other.maintain(real).unwrap_err().to_string();
        assert!(busy.contains("stop the daemon"), "{busy}");
        assert_eq!(daemon.stats()?["by_source"][0]["records"], 1);
        drop(other);
        assert_eq!(daemon.maintain(real)?["expired"], 2);
        assert!(daemon.get(&stale).is_err());
        assert!(daemon.get(&fresh).is_ok() && daemon.get(&kept).is_ok());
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
