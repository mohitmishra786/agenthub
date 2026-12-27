use anyhow::{Result, ensure};
use hub_adapters::{opencode, parse, pruner};
use hub_redact::scrub;
use hub_schema::{Config, HarnessKind};
use hub_store::{Record, Store, hash};
use rusqlite::OptionalExtension;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::Path,
};

pub fn scan(cfg: &Config, dry: bool) -> Result<()> {
    let db = Store::open(&cfg.home)?;
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    for (kind, default) in [
        (HarnessKind::ClaudeCode, ".claude/projects"),
        (HarnessKind::Codex, ".codex/sessions"),
        (HarnessKind::GeminiCli, ".gemini/tmp"),
        (HarnessKind::OpenCode, ".local/share/opencode/opencode.db"),
    ] {
        let defaults = vec![home.join(default)];
        for root in cfg.logs.get(kind.name()).unwrap_or(&defaults) {
            if root.try_exists()? {
                visit(&db, kind, root, cfg.prune, dry, 0)?;
            }
        }
    }
    Ok(())
}
fn visit(
    store: &Store,
    kind: HarnessKind,
    path: &Path,
    prune: bool,
    dry: bool,
    depth: u8,
) -> Result<()> {
    let m = path.symlink_metadata()?;
    if m.is_dir() && depth < 10 {
        for entry in fs::read_dir(path)?.flatten() {
            if visit(store, kind, &entry.path(), prune, dry, depth + 1).is_err() {
                eprintln!("{}: skipped unreadable or invalid log", kind.name());
            }
        }
    } else if m.is_file() {
        let ext = path
            .extension()
            .and_then(|v| v.to_str())
            .unwrap_or_default();
        if ext == "jsonl"
            || (kind == HarnessKind::GeminiCli
                && ext == "json"
                && path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .starts_with("session-"))
            || (kind == HarnessKind::OpenCode && ext == "db")
        {
            tail(store, kind, path, prune, dry)?;
        }
    }
    Ok(())
}
pub fn tail(store: &Store, h: HarnessKind, p: &Path, prune: bool, dry: bool) -> Result<()> {
    let mut file = fs::File::open(p)?;
    let meta = file.metadata()?;
    // APFS may backdate birth time when mtime is moved earlier. Use a
    // stable prefix of the first complete record to distinguish inode reuse.
    let mut prefix = Vec::new();
    if p.extension().is_some_and(|s| s == "jsonl") {
        BufReader::new(file.by_ref().take(4096)).read_until(b'\n', &mut prefix)?;
    }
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
    let mut prior_session:Option<String>=store.db.query_row("SELECT session FROM records WHERE source=? AND session!=source ORDER BY off DESC LIMIT 1",[&source],|r|r.get(0)).optional()?;
    let mut ingest = |off: i64, line: &str| -> Result<()> {
        let payload = scrub(line);
        let u = parse(h, &payload);
        if !u.session.is_empty() {
            prior_session = Some(u.session);
        }
        let session = prior_session.as_deref().unwrap_or(&source);
        store.append(Record {
            source: &source,
            offset: off,
            origin: h.name(),
            session,
            tokens_in: u.input,
            tokens_out: u.output,
            payload: &payload,
        })?;
        Ok(())
    };
    if p.extension().is_some_and(|s| s == "db") {
        return opencode::read(p, offset, |i, v| ingest(i, &v));
    }
    if p.extension().is_some_and(|s| s == "json") {
        ensure!(meta.len() < 32 * 1024 * 1024, "session too large");
        let v: serde_json::Value = serde_json::from_reader(file)?;
        if let Some(a) = v["messages"].as_array() {
            for (i, m) in a.iter().enumerate().skip(offset as usize) {
                ingest(i as i64 + 1, &m.to_string())?
            }
        }
        return Ok(());
    }
    ensure!(meta.len() >= offset as u64, "log truncated");
    file.seek(SeekFrom::Start(offset as u64))?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .by_ref()
            .take(4 * 1024 * 1024 + 1)
            .read_line(&mut line)?;
        if n == 0 || !line.ends_with('\n') {
            break;
        }
        offset += n as i64;
        ingest(offset, &line)?;
    }
    if prune {
        let active = store
            .db
            .query_row("SELECT EXISTS(SELECT 1 FROM leases)", [], |r| r.get(0))?;
        if pruner::eligible(p, &meta, store.checkpoint(&source)? as u64, active)? {
            // Re-read every line and compare with the committed, verified blob.
            let mut pos = 0i64;
            for line in BufReader::new(fs::File::open(p)?).split(b'\n') {
                let mut bytes = line?;
                bytes.push(b'\n');
                pos += bytes.len() as i64;
                let id: String = store.db.query_row(
                    "SELECT blob FROM records WHERE source=? AND off=?",
                    rusqlite::params![source, pos],
                    |r| r.get(0),
                )?;
                ensure!(
                    store.get(&id)? == scrub(std::str::from_utf8(&bytes)?).as_bytes(),
                    "log changed since archival"
                );
            }
            if dry {
                eprintln!("would prune archived source {source}");
            } else if pruner::eligible(p, &meta, pos as u64, active)? {
                fs::remove_file(p)?;
            }
        }
    }
    Ok(())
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
