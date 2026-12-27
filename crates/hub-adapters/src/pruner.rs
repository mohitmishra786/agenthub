//! Only rotate closed, completely checkpointed JSONL files.
use anyhow::Result;
use std::{fs::Metadata, os::unix::fs::MetadataExt, path::Path, time::Duration};
pub fn eligible(path: &Path, initial: &Metadata, committed: u64, active: bool) -> Result<bool> {
    let m = path.symlink_metadata()?;
    Ok(!active
        && m.is_file()
        && m.nlink() == 1
        && m.len() > 0
        && m.len() == committed
        && m.dev() == initial.dev()
        && m.ino() == initial.ino()
        && m.modified()? == initial.modified()?
        && m.modified()?.elapsed().unwrap_or_default() >= Duration::from_secs(600)
        && path.extension().is_some_and(|s| s == "jsonl"))
}
