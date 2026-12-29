//! Allocated blocks and byte lengths answer different questions for a small-file CAS.
use super::*;
use std::os::unix::fs::MetadataExt;

#[derive(Default, Clone, Copy)]
pub(crate) struct Size {
    pub logical: u64,
    pub allocated: u64,
    pub files: u64,
}
impl Size {
    fn include(&mut self, other: Self) {
        self.logical += other.logical;
        self.allocated += other.allocated;
        self.files += other.files;
    }
    fn report(self) -> Value {
        json!({"logical_bytes":self.logical,"allocated_bytes":self.allocated,"files":self.files})
    }
}
pub(crate) fn measure(path: &Path) -> Result<Size> {
    let mut total = Size::default();
    let m = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(total),
        Err(e) => return Err(e.into()),
    };
    if m.is_file() {
        total = Size {
            logical: m.len(),
            allocated: m.blocks() * 512,
            files: 1,
        }
    } else if m.is_dir() {
        for entry in fs::read_dir(path)? {
            total.include(measure(&entry?.path())?)
        }
    }
    Ok(total)
}
pub fn report(db: &Connection, home: &Path) -> Result<Value> {
    let mut storage = json!({});
    let mut total = Size::default();
    for path in ["state.db", "state.db-wal", "state.db-shm", "blobs"] {
        let size = measure(&home.join(path))?;
        storage[path] = size.report();
        total.include(size);
    }
    storage["total"] = total.report();
    // Part of the database.
    storage["packed"] = db.query_row(
        "SELECT (SELECT count(*) FROM packed),count(*),coalesce(sum(raw),0),coalesce(sum(length(data)),0) FROM pack_frames",
        [],
        |r| {
            Ok(json!({"blobs":r.get::<_,i64>(0)?,"frames":r.get::<_,i64>(1)?,
                "unpacked_bytes":r.get::<_,i64>(2)?,"stored_bytes":r.get::<_,i64>(3)?}))
        },
    )?;
    Ok(storage)
}

pub(crate) fn available(home: &Path) -> Result<u64> {
    let stat = rustix::fs::statvfs(home)?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}
pub fn estimate(db: &Connection, home: &Path) -> Result<Value> {
    let available = available(home)?;
    let (size,free):(i64,i64)=db.query_row(
        "SELECT page_count*page_size,freelist_count*page_size FROM pragma_page_count,pragma_page_size,pragma_freelist_count",
        [],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let bytes = u64::try_from(size)?.max(fs::metadata(home.join("state.db"))?.len());
    let required = bytes.saturating_mul(2).saturating_add(64 << 20);
    Ok(
        json!({"database_bytes":bytes,"free_page_bytes":free,"required_bytes":required,
        "available_bytes":available,"enough_space":available>=required}),
    )
}
pub fn check(plan: &Value) -> Result<()> {
    ensure!(
        plan["enough_space"] == true,
        "insufficient space for SQLite rebuild (need {} bytes, {} available)",
        plan["required_bytes"],
        plan["available_bytes"]
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reports_allocation_preflights_and_vacuums_under_lock() -> Result<()> {
        let t = tempfile::tempdir()?;
        let vacuum = Upkeep {
            vacuum: true,
            ..Default::default()
        };
        let mut db = Store::open(t.path())?;
        db.put(&scrub("sample"))?;
        let data = db.stats()?;
        assert_eq!(data["storage"]["blobs"]["files"], 1);
        for key in ["allocated_bytes", "logical_bytes"] {
            assert!(data["storage"]["blobs"][key].as_u64().unwrap() > 0);
        }
        db.db.execute_batch("CREATE TABLE transient(x); INSERT INTO transient VALUES(zeroblob(1048576)); DROP TABLE transient;")?;
        let other = Store::open(t.path())?;
        assert!(db.maintain(vacuum).is_err());
        drop(other);
        let plan = db.maintain(Upkeep {
            dry: true,
            ..vacuum
        })?["vacuum"]
            .take();
        assert!(plan["free_page_bytes"].as_u64().unwrap() >= 1048576);
        assert!(
            plan["required_bytes"].as_u64().unwrap()
                >= 2 * plan["database_bytes"].as_u64().unwrap() + (64 << 20)
        );
        assert!(check(&json!({"enough_space":false})).is_err());
        let done = db.maintain(vacuum)?["vacuum"].take();
        assert!(done["after_bytes"].as_u64().unwrap() < plan["database_bytes"].as_u64().unwrap());
        Ok(())
    }
}
