//! Read a database without opening it in place. Capture a stable pair and let
//! SQLite reconstruct its own WAL index in the private temporary directory.
use anyhow::{Result, ensure};
use memcage_microvm::workspace::clone_file;
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;

const COPY_LIMIT: u64 = 256 * 1024 * 1024;

#[derive(PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    header: Vec<u8>,
}
fn stamp(path: &Path) -> Result<Option<Stamp>> {
    let m = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(m.is_file(), "invalid database file");
    let mut header = vec![];
    fs::File::open(path)?.take(100).read_to_end(&mut header)?;
    Ok(Some(Stamp {
        dev: m.dev(),
        ino: m.ino(),
        len: m.len(),
        modified: (m.mtime(), m.mtime_nsec()),
        changed: (m.ctime(), m.ctime_nsec()),
        header,
    }))
}
fn copy(src: &Path, dst: &Path, expected: &Stamp, remaining: &mut u64) -> Result<()> {
    match clone_file(src, dst) {
        Ok(()) => {}
        Err(memcage_core::MemcageError::UnsupportedPlatform) => {
            ensure!(
                expected.len <= *remaining,
                "database copy exceeds the 256 MiB fallback budget"
            );
            *remaining -= expected.len;
            let mut out = fs::OpenOptions::new()
                .mode(0o600)
                .create_new(true)
                .write(true)
                .open(dst)?;
            let mut source = fs::File::open(src)?.take(expected.len);
            ensure!(
                std::io::copy(&mut source, &mut out)? == expected.len,
                "short database snapshot"
            );
            out.flush()?;
        }
        Err(e) => return Err(e.into()),
    }
    let meta = dst.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() == expected.len,
        "database changed during snapshot"
    );
    fs::set_permissions(dst, fs::Permissions::from_mode(0o600))?;
    Ok(())
}
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Copy the database to `snapshot.db` in a private directory.
pub fn capture(path: &Path) -> Result<TempDir> {
    let wal = sidecar(path, "-wal");
    let journal = sidecar(path, "-journal");
    for _ in 0..3 {
        let Some(main) = stamp(path)? else {
            anyhow::bail!("database missing")
        };
        let before = stamp(&wal)?;
        if stamp(&journal)?.is_some_and(|s| s.len > 0) {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        let dir = tempfile::Builder::new()
            .prefix("hub-snapshot-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let mut remaining = COPY_LIMIT;
        let result = (|| {
            copy(path, &dir.path().join("snapshot.db"), &main, &mut remaining)?;
            if let Some(w) = before.as_ref().filter(|w| w.len > 0) {
                copy(&wal, &dir.path().join("snapshot.db-wal"), w, &mut remaining)?;
            }
            Ok::<_, anyhow::Error>(())
        })();
        if stamp(path)?.as_ref() == Some(&main)
            && stamp(&wal)? == before
            && stamp(&journal)?.is_none_or(|s| s.len == 0)
        {
            result?;
            return Ok(dir);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    anyhow::bail!("database busy, retry later")
}
