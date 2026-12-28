//! Take one inventory per enabled vendor, independent of the moving clock.
//! Store no raw paths or message bodies. Skipping is never archival.
use anyhow::{Result, ensure};
use hub_adapters::{opencode, parse};
use hub_redact::scrub;
use hub_schema::{Config, HarnessKind};
use hub_store::{Store, hash};
use rusqlite::{OptionalExtension, params};
use serde_json::Value;
use std::time::UNIX_EPOCH;
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::SystemTime,
};

pub(super) fn logical(path: &Path) -> Result<PathBuf> {
    let p = path.canonicalize()?;
    Ok(if p.extension().is_some_and(|e| e == "zst") {
        p.with_extension("")
    } else {
        p
    })
}
pub(super) fn fingerprint(path: &Path, prefix: &[u8]) -> String {
    hash(
        format!(
            "{}:{}",
            hash(path.as_os_str().as_encoded_bytes()),
            hash(prefix)
        )
        .as_bytes(),
    )
}
pub(super) fn sqlite_key(meta: &fs::Metadata) -> String {
    hash(format!("opencode:{}:{}", meta.dev(), meta.ino()).as_bytes())
}
pub(super) fn gemini_key(path: &Path, v: &Value) -> String {
    let id = v["sessionId"]
        .as_str()
        .or_else(|| v["session_id"].as_str())
        .unwrap_or_default();
    fingerprint(path, id.as_bytes())
}

struct Boundary {
    key: String,
    file: String,
    off: i64,
    line: i64,
    session: String,
    cutoff: i64,
}
fn capture(kind: HarnessKind, path: &Path, cutoff: i64) -> Result<Option<Boundary>> {
    let logical = logical(path)?;
    let file = hash(logical.as_os_str().as_encoded_bytes());
    let input = fs::File::open(path)?;
    let meta = input.metadata()?;
    let mut b = Boundary {
        file,
        key: String::new(),
        off: 0,
        line: 0,
        session: String::new(),
        cutoff,
    };
    if kind == HarnessKind::OpenCode {
        let Some(snapshot) = opencode::Snapshot::open(path)? else {
            return Ok(None);
        };
        b.key = sqlite_key(&meta);
        b.off = snapshot.last_id()?;
    } else if path.extension().is_some_and(|s| s == "json") {
        ensure!(meta.len() < 32 * 1024 * 1024, "session too large");
        let v: Value = serde_json::from_reader(input.take(meta.len()))?;
        b.key = gemini_key(&logical, &v);
        b.off = v["messages"].as_array().map_or(0, |a| a.len() as i64);
    } else {
        let src = input.take(meta.len());
        let mut reader: Box<dyn BufRead> = if path.extension().is_some_and(|s| s == "zst") {
            Box::new(BufReader::new(zstd::Decoder::new(src)?))
        } else {
            Box::new(BufReader::new(src))
        };
        // Read only the initial header for session attribution. Count complete
        // lines in fixed-size buffers, leaving a torn final record uncommitted.
        let mut header = vec![];
        let mut consumed = 0;
        loop {
            let bytes = reader.fill_buf()?;
            if bytes.is_empty() {
                break;
            }
            if b.line == 0 && header.len() < 4096 {
                let n = bytes
                    .iter()
                    .position(|b| *b == b'\n')
                    .map_or(bytes.len(), |p| p + 1);
                header.extend_from_slice(&bytes[..n.min(4096 - header.len())]);
            }
            for (i, ch) in bytes.iter().enumerate() {
                if *ch == b'\n' {
                    b.line += 1;
                    b.off = consumed + i as i64 + 1;
                }
            }
            let n = bytes.len();
            reader.consume(n);
            consumed += n as i64;
        }
        b.key = fingerprint(&logical, &header);
        if let Ok(text) = std::str::from_utf8(&header) {
            b.session = parse(kind, &scrub(text)).session;
        }
    }
    Ok((b.off > 0).then_some(b))
}

pub(super) fn inventory(
    db: &Store,
    cfg: &Config,
    kind: HarnessKind,
    files: &[(SystemTime, PathBuf, bool)],
) -> Result<()> {
    if cfg.logs.get(kind.name()).is_some_and(Vec::is_empty)
        || db
            .db
            .prepare("SELECT 1 FROM inventory WHERE origin=?")?
            .exists([kind.name()])?
    {
        return Ok(());
    }
    let (days, tail) = cfg.logs.history(kind);
    let cutoff = if tail {
        -1
    } else {
        (hub_schema::now() - i64::from(days) * 86400) * 1000
    };
    let mut boundaries = vec![];
    if tail || days > 0 {
        for (mtime, path, _) in files {
            let ms = mtime
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            if (tail || kind == HarnessKind::OpenCode || ms < cutoff.max(0) as u128)
                && let Some(b) = capture(kind, path, cutoff)?
            {
                boundaries.push(b);
            }
        }
    }
    db.batch(|| {
        if db
            .db
            .execute("INSERT OR IGNORE INTO inventory VALUES(?)", [kind.name()])?
            > 0
        {
            for b in boundaries {
                db.db.execute(
                    "INSERT OR IGNORE INTO historical VALUES(?,?,?,?,?,?)",
                    params![b.key, b.file, b.off, b.line, b.session, b.cutoff],
                )?;
            }
        }
        Ok(())
    })
}

pub(super) fn boundary(db: &Store, key: &str) -> Result<Option<(i64, i64, String, i64)>> {
    Ok(db
        .db
        .query_row(
            "SELECT boundary,line,session,cutoff FROM historical WHERE fingerprint=?",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?)
}
