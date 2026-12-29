//! Packs small blobs into compressed frames inside the database. A file takes at
//! least one 4 KiB block, and records that follow each other compress far better
//! together. New blobs are files first, so writing them stays simple and durable.
//!
//! A frame is read back and every blob in it verified before the commit. Only then
//! are the files deleted. A crash leaves files that are also packed, never a gap.
use super::*;
use std::collections::HashSet;

/// A frame is complete at this size. Reading a blob unpacks its whole frame.
const FRAME: usize = 256 << 10;
/// Larger blobs stay files. They compress well alone and waste little space.
const LARGEST: usize = FRAME;
/// Bounds the memory and the time of one transaction.
const FRAMES: usize = 4;
/// Free space to leave to everything else.
const RESERVE: u64 = 64 << 20;

type Digest = [u8; 32];

#[derive(Default)]
struct Frame {
    raw: Vec<u8>,
    blobs: Vec<(Digest, usize, usize)>,
}
impl Frame {
    fn add(&mut self, hash: Digest, bytes: &[u8]) {
        self.blobs.push((hash, self.raw.len(), bytes.len()));
        self.raw.extend_from_slice(bytes);
    }
}
#[derive(Default, Debug)]
pub struct Packed {
    pub blobs: usize,
    pub frames: usize,
    /// Files that could not be read. They stay where they are.
    pub skipped: usize,
    /// Whether more complete frames are waiting.
    pub more: bool,
}
impl Packed {
    fn report(&self) -> Value {
        json!({"blobs":self.blobs,"frames":self.frames,"skipped":self.skipped})
    }
}

/// The frame that was unpacked last. Neighbors are usually read together.
#[derive(Default)]
pub(crate) struct Cache(Option<(i64, Vec<u8>)>);

fn digest(id: &str) -> Result<Digest> {
    Ok(*blake3::Hash::from_hex(id)?.as_bytes())
}
fn unpack(db: &Connection, frame: i64) -> Result<Vec<u8>> {
    let (size, data): (usize, Vec<u8>) = db
        .prepare_cached("SELECT raw,data FROM pack_frames WHERE id=?")?
        .query_row([frame], |r| Ok((r.get(0)?, r.get(1)?)))?;
    ensure!(size <= 2 * FRAME, "corrupt archive");
    let raw = zstd::bulk::decompress(&data, size)?;
    ensure!(raw.len() == size, "corrupt archive");
    Ok(raw)
}
fn slice<'a>(raw: &'a [u8], hash: &Digest, start: usize, len: usize) -> Result<&'a [u8]> {
    let bytes = start.checked_add(len).and_then(|end| raw.get(start..end));
    match bytes {
        Some(bytes) if blake3::hash(bytes).as_bytes() == hash => Ok(bytes),
        _ => anyhow::bail!("corrupt archive"),
    }
}
type Encoder = zstd::bulk::Compressor<'static>;
fn encoder() -> Result<Encoder> {
    let mut encoder = Encoder::new(3)?;
    encoder.include_checksum(true)?;
    Ok(encoder)
}
/// Adds a frame and checks what the database returns for it.
fn insert(db: &Connection, frame: &Frame, encoder: &mut Encoder) -> Result<i64> {
    let data = encoder.compress(&frame.raw)?;
    db.prepare_cached("INSERT INTO pack_frames(raw,data) VALUES(?,?)")?
        .execute(params![frame.raw.len(), data])?;
    let id = db.last_insert_rowid();
    let stored = unpack(db, id)?;
    for (hash, start, len) in &frame.blobs {
        slice(&stored, hash, *start, *len)?;
    }
    Ok(id)
}

impl Store {
    /// Completes the start of a blob ID, as handoffs show it.
    pub fn evidence(&self, start: &str) -> Result<String> {
        ensure!(
            (12..=64).contains(&start.len()) && start.bytes().all(|b| b.is_ascii_hexdigit()),
            "an evidence ID has 12 to 64 hexadecimal digits"
        );
        let start = start.to_ascii_lowercase();
        if start.len() == 64 {
            return Ok(start);
        }
        let mut found: Vec<String> = self
            .db
            .prepare_cached(
                "SELECT lower(hex(hash)) FROM packed WHERE hash BETWEEN ? AND ? LIMIT 2",
            )?
            .query_map(
                [
                    digest(&format!("{start:0<64}"))?,
                    digest(&format!("{start:f<64}"))?,
                ],
                |r| r.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        for file in std::fs::read_dir(&self.blobs)?.flatten() {
            if let Ok(name) = file.file_name().into_string()
                && name.len() == 64
                && name.starts_with(&start)
                && !found.contains(&name)
            {
                found.push(name);
            }
        }
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => anyhow::bail!("nothing in the archive has this ID"),
            _ => anyhow::bail!("more than one record starts like this, use a longer ID"),
        }
    }
    fn is_packed(&self, hash: &Digest) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached("SELECT 1 FROM packed WHERE hash=?")?
            .exists([hash])?)
    }
    /// Reads a packed blob as `db` sees it.
    pub(super) fn packed(&self, db: &Connection, id: &str) -> Result<Option<Vec<u8>>> {
        let hash = digest(id)?;
        let place: Option<(i64, usize, usize)> = db
            .prepare_cached("SELECT frame,start,len FROM packed WHERE hash=?")?
            .query_row([hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((frame, start, len)) = place else {
            return Ok(None);
        };
        let mut cache = self.unpacked.borrow_mut();
        // Garbage collection can give the number of a frame to another one, which
        // the hash reveals.
        if let Some((id, raw)) = &cache.0
            && *id == frame
            && let Ok(bytes) = slice(raw, &hash, start, len)
        {
            return Ok(Some(bytes.to_vec()));
        }
        let raw = unpack(db, frame)?;
        let bytes = slice(&raw, &hash, start, len)?.to_vec();
        cache.0 = Some((frame, raw));
        Ok(Some(bytes))
    }
    /// Packs the files of recent records until `stop` returns true. Leaves the last
    /// ones alone, because they do not fill a frame yet.
    pub fn pack(&self, stop: impl Fn() -> bool) -> Result<Packed> {
        self.durably(|| self.pack_from(false, stop))
    }
    /// Packs everything there is. Only for a caller that uses the store alone.
    pub(super) fn pack_all(&self) -> Result<Value> {
        let home = self.blobs.parent().unwrap();
        let loose = space::measure(&self.blobs)?.logical;
        ensure!(
            space::available(home)? >= loose + RESERVE,
            "insufficient space for packing (need {} bytes)",
            loose + RESERVE
        );
        self.durably(|| {
            self.db
                .execute("UPDATE pack_cursor SET record=0 WHERE record<>0", [])?;
            let packed = self.pack_from(true, || false)?;
            let mut report = packed.report();
            report["removed_copies"] = json!(self.remove_copies()?);
            Ok(report)
        })
    }
    /// A commit has to reach the drive itself before the files are deleted.
    fn durably<T>(&self, run: impl FnOnce() -> Result<T>) -> Result<T> {
        self.db.execute_batch("PRAGMA fullfsync=ON")?;
        let result = run();
        self.db.execute_batch("PRAGMA fullfsync=OFF")?;
        result
    }
    fn pack_from(&self, all: bool, stop: impl Fn() -> bool) -> Result<Packed> {
        let mut total = Packed::default();
        let (cursor, last): (i64, i64) = self.db.query_row(
            "SELECT record,(SELECT coalesce(max(id),0) FROM records) FROM pack_cursor",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        // The newest records can be deleted, and their numbers used again.
        let mut position = cursor.min(last);
        let mut committed = position;
        let mut frame = Frame::default();
        let mut full: Vec<Frame> = Vec::new();
        let mut encoder = encoder()?;
        let mut seen = HashSet::new();
        loop {
            let page = self
                .db
                .prepare_cached(
                    "SELECT id,blob FROM records WHERE id>? AND NOT EXISTS
                     (SELECT 1 FROM packed WHERE hash=unhex(blob)) ORDER BY id LIMIT 512",
                )?
                .query_map([position], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
            let end = page.len() < 512;
            for (record, id) in page {
                position = record;
                let hash = digest(&id)?;
                if seen.contains(&hash) {
                    continue;
                }
                match self.loose(&id) {
                    Ok(Some(bytes)) if bytes.len() <= LARGEST => {
                        seen.insert(hash);
                        frame.add(hash, &bytes);
                    }
                    Ok(Some(_)) => {}
                    // An earlier record of this page had the same blob.
                    Ok(None) if self.is_packed(&hash)? => {}
                    // Reported when somebody reads it. Nothing is lost by waiting.
                    Ok(None) | Err(_) => total.skipped += 1,
                }
                if frame.raw.len() >= FRAME {
                    full.push(std::mem::take(&mut frame));
                    committed = record;
                }
                if full.len() == FRAMES {
                    self.commit(&mut full, committed, &mut encoder, &mut total)?;
                    seen = frame.blobs.iter().map(|(hash, ..)| *hash).collect();
                    if stop() {
                        total.more = true;
                        return Ok(total);
                    }
                }
            }
            if end {
                break;
            }
        }
        if all && !frame.blobs.is_empty() {
            full.push(frame);
            committed = position;
        }
        if !full.is_empty() {
            self.commit(&mut full, committed, &mut encoder, &mut total)?;
        }
        Ok(total)
    }
    fn commit(
        &self,
        full: &mut Vec<Frame>,
        cursor: i64,
        encoder: &mut Encoder,
        total: &mut Packed,
    ) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        for frame in &*full {
            let id = insert(&tx, frame, encoder)?;
            let mut place = tx.prepare_cached("INSERT OR IGNORE INTO packed VALUES(?,?,?,?)")?;
            for (hash, start, len) in &frame.blobs {
                place.execute(params![hash, id, start, len])?;
            }
        }
        tx.execute("UPDATE pack_cursor SET record=?", [cursor])?;
        self.fault("before commit")?;
        tx.commit()?;
        self.fault("after commit")?;
        for frame in full.drain(..) {
            total.frames += 1;
            total.blobs += frame.blobs.len();
            for (hash, ..) in &frame.blobs {
                remove(
                    &self
                        .blobs
                        .join(blake3::Hash::from_bytes(*hash).to_hex().as_str()),
                )?;
                self.fault("while deleting")?;
            }
        }
        Ok(())
    }
    /// Deletes files that a crash left behind although they are packed.
    fn remove_copies(&self) -> Result<usize> {
        let mut removed = 0;
        for entry in fs::read_dir(&self.blobs)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(id) = name.to_str().filter(|name| name.len() == 64)
                && self.packed(&self.db, id).is_ok_and(|blob| blob.is_some())
            {
                remove(&entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }
    /// Rewrites frames of which less than half is still in use. Only for a caller
    /// that uses the store alone.
    pub(super) fn compact(&self) -> Result<usize> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        tx.execute_batch(
            "CREATE TEMP TABLE sparse AS SELECT id FROM pack_frames
             LEFT JOIN (SELECT frame,sum(len) AS used FROM packed GROUP BY frame) ON frame=id
             WHERE coalesce(used,0)*2<raw",
        )?;
        let count: usize = tx.query_row("SELECT count(*) FROM sparse", [], |r| r.get(0))?;
        {
            let mut blobs = tx.prepare(
                "SELECT frame,hash,start,len FROM packed WHERE frame IN (SELECT id FROM sparse)
                 ORDER BY frame,start",
            )?;
            let places = blobs
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<(i64, Digest, usize, usize)>>>()?;
            let mut source: Option<(i64, Vec<u8>)> = None;
            let mut frame = Frame::default();
            let mut encoder = encoder()?;
            let last = places.len();
            for (i, (id, hash, start, len)) in places.into_iter().enumerate() {
                if source.as_ref().is_none_or(|(open, _)| *open != id) {
                    source = Some((id, unpack(&tx, id)?));
                }
                let (_, raw) = source.as_ref().unwrap();
                frame.add(hash, slice(raw, &hash, start, len)?);
                if frame.raw.len() >= FRAME || i + 1 == last {
                    let id = insert(&tx, &frame, &mut encoder)?;
                    let mut place =
                        tx.prepare_cached("UPDATE packed SET frame=?,start=? WHERE hash=?")?;
                    for (hash, start, _) in &frame.blobs {
                        place.execute(params![id, start, hash])?;
                    }
                    frame = Frame::default();
                }
            }
        }
        tx.execute_batch(
            "DELETE FROM pack_frames WHERE id IN (SELECT id FROM sparse); DROP TABLE sparse;",
        )?;
        self.fault("before commit")?;
        tx.commit()?;
        Ok(count)
    }
    /// Lets a test end the work at a given step, as a crash would.
    #[cfg(test)]
    fn fault(&self, step: &str) -> Result<()> {
        ensure!(self.crash.get() != step, "crash {step}");
        Ok(())
    }
    #[cfg(not(test))]
    #[expect(clippy::unused_self, clippy::unnecessary_wraps)]
    fn fault(&self, _: &str) -> Result<()> {
        Ok(())
    }
}
fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(i: usize) -> Scrubbed {
        let words = ["alpha", "beta", "gamma", "delta", "path", "result", "error"];
        let body: String = (0..150)
            .map(|k| format!("{}{} ", words[(i * 7 + k * k) % 7], (i * 31 + k * 17) % 97))
            .collect();
        scrub(&json!({"n":i,"text":body}).to_string())
    }
    fn fill(db: &Store, from: usize, to: usize) -> Result<Vec<String>> {
        fill_from(db, "log", from, to)
    }
    fn fill_from(db: &Store, source: &str, from: usize, to: usize) -> Result<Vec<String>> {
        db.batch(|| {
            (from..to)
                .map(|i| {
                    db.append(Record {
                        source,
                        offset: i as i64 + 1,
                        origin: "claude",
                        session: "s",
                        tokens_in: 1,
                        tokens_out: 1,
                        observed: (0, 0),
                        truncated: false,
                        payload: &text(i),
                    })
                })
                .collect()
        })
    }
    fn files(db: &Store) -> Result<usize> {
        let names = fs::read_dir(&db.blobs)?.collect::<std::io::Result<Vec<_>>>()?;
        Ok(names.iter().filter(|e| e.path().is_file()).count())
    }
    fn all_readable(db: &Store, ids: &[String]) -> Result<()> {
        for (i, id) in ids.iter().enumerate() {
            ensure!(db.get(id)? == text(i).as_bytes(), "blob {i} differs");
        }
        Ok(())
    }
    fn export(db: &Store) -> Result<Vec<u8>> {
        let mut out = vec![];
        db.export(&mut out, true)?;
        Ok(out)
    }

    #[test]
    fn packing_is_lossless_and_leaves_the_tail() -> Result<()> {
        let t = tempfile::tempdir()?;
        let mut db = Store::open(t.path())?;
        let ids = fill(&db, 0, 900)?;
        let before = export(&db)?;
        let done = db.pack(|| false)?;
        assert!(
            done.frames >= 2 && done.blobs < 900 && !done.more,
            "{done:?}"
        );
        assert_eq!(files(&db)?, 900 - done.blobs);
        all_readable(&db, &ids)?;
        // Nothing to do until another frame is full.
        assert_eq!(db.pack(|| false)?.frames, 0);
        // A known blob is not written again.
        db.put(&text(0))?;
        assert_eq!(files(&db)?, 900 - done.blobs);
        let report = db.maintain(Upkeep {
            pack: true,
            vacuum: true,
            ..Default::default()
        })?;
        assert_eq!(report["pack"]["blobs"], 900 - done.blobs);
        assert_eq!(files(&db)?, 0);
        assert_eq!(export(&db)?, before);
        let packed = &db.stats()?["storage"]["packed"];
        assert_eq!(packed["blobs"], 900);
        assert!(packed["stored_bytes"].as_u64() < packed["unpacked_bytes"].as_u64());
        Ok(())
    }
    #[test]
    fn repeated_records_are_not_reported_as_unreadable() -> Result<()> {
        let t = tempfile::tempdir()?;
        let mut db = Store::open(t.path())?;
        // The blobs of the second log are packed while its records are on the page.
        let ids = fill(&db, 0, 960)?;
        fill_from(&db, "copy", 0, 60)?;
        let report = db.maintain(Upkeep {
            pack: true,
            ..Default::default()
        })?;
        assert_eq!(report["pack"]["blobs"], 960);
        assert_eq!(report["pack"]["skipped"], 0);
        all_readable(&db, &ids)
    }
    #[test]
    fn a_crash_at_any_step_loses_nothing() -> Result<()> {
        for step in ["before commit", "after commit", "while deleting"] {
            let t = tempfile::tempdir()?;
            let mut db = Store::open(t.path())?;
            let ids = fill(&db, 0, 600)?;
            db.crash.set(step);
            assert!(db.pack(|| false).is_err());
            drop(db);
            db = Store::open(t.path())?;
            all_readable(&db, &ids)?;
            let expected = if step == "while deleting" { 599 } else { 600 };
            assert_eq!(files(&db)?, expected, "{step}");
            db.maintain(Upkeep {
                pack: true,
                ..Default::default()
            })?;
            assert_eq!(files(&db)?, 0, "{step}");
            all_readable(&db, &ids)?;
        }
        Ok(())
    }
    #[test]
    fn a_damaged_frame_is_reported_and_can_be_healed() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let ids = fill(&db, 0, 600)?;
        db.pack(|| false)?;
        let data: Vec<u8> =
            db.db
                .query_row("SELECT data FROM pack_frames WHERE id=1", [], |r| r.get(0))?;
        for damage in ["flip", "short", "gone"] {
            let mut bad = data.clone();
            match damage {
                "flip" => bad[data.len() / 2] ^= 0x55,
                "short" => bad.truncate(data.len() / 2),
                _ => {}
            }
            if damage == "gone" {
                db.db.execute("DELETE FROM pack_frames WHERE id=1", [])?;
            } else {
                db.db
                    .execute("UPDATE pack_frames SET data=? WHERE id=1", [bad])?;
            }
            db.unpacked.borrow_mut().0 = None;
            assert!(db.get(&ids[0]).is_err(), "{damage}");
            // Other frames are not affected.
            db.get(&ids[599])?;
        }
        // The next copy of the same content is kept as a file and found first.
        assert_eq!(db.put(&text(0))?, ids[0]);
        assert_eq!(db.get(&ids[0])?, text(0).as_bytes());
        Ok(())
    }
    #[test]
    fn a_damaged_file_is_never_packed_or_deleted() -> Result<()> {
        let t = tempfile::tempdir()?;
        let mut db = Store::open(t.path())?;
        let ids = fill(&db, 0, 20)?;
        fs::write(db.blobs.join(&ids[3]), b"torn")?;
        let report = db.maintain(Upkeep {
            pack: true,
            ..Default::default()
        })?;
        assert_eq!(report["pack"]["skipped"], 1);
        assert_eq!(fs::read(db.blobs.join(&ids[3]))?, b"torn");
        assert!(db.get(&ids[3]).is_err());
        assert_eq!(db.get(&ids[4])?, text(4).as_bytes());
        Ok(())
    }
    #[test]
    fn collection_deletes_packed_blobs_and_rewrites_sparse_frames() -> Result<()> {
        let t = tempfile::tempdir()?;
        let mut db = Store::open(t.path())?;
        let ids = fill(&db, 0, 900)?;
        db.maintain(Upkeep {
            pack: true,
            ..Default::default()
        })?;
        let frames = |db: &Store| -> Result<i64> {
            Ok(db
                .db
                .query_row("SELECT count(*) FROM pack_frames", [], |r| r.get(0))?)
        };
        let before = frames(&db)?;
        // Keep every fifth record.
        db.db
            .execute("UPDATE records SET ts=0 WHERE off%5<>1", [])?;
        let old = Upkeep {
            days: Some(1),
            ..Default::default()
        };
        assert_eq!(db.maintain(Upkeep { dry: true, ..old })?["expired"], 720);
        all_readable(&db, &ids)?;
        db.crash.set("before commit");
        assert!(db.maintain(old).is_err());
        db.crash.set("");
        db.maintain(old)?;
        assert!(frames(&db)? < before);
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(db.get(id).is_ok(), i % 5 == 0, "blob {i}");
        }
        Ok(())
    }
    #[test]
    fn a_reader_with_an_older_view_finds_packed_blobs() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let ids = fill(&db, 0, 600)?;
        let reader = Store::open(t.path())?;
        let view = reader.db.unchecked_transaction()?;
        let _: i64 = view.query_row("SELECT count(*) FROM records", [], |r| r.get(0))?;
        assert!(db.pack(|| false)?.blobs > 0);
        all_readable(&reader, &ids)
    }
    #[test]
    fn stopping_continues_later() -> Result<()> {
        let t = tempfile::tempdir()?;
        let db = Store::open(t.path())?;
        let ids = fill(&db, 0, 6000)?;
        let first = db.pack(|| true)?;
        assert!(first.more);
        assert_eq!(first.frames, FRAMES);
        assert!(!db.pack(|| false)?.more);
        all_readable(&db, &ids[..200])
    }
}
