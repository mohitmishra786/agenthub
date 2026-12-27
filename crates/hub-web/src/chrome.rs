//! Dedicated browser profiles. No implicit installation or user profile attachment.
use anyhow::{Context, Result, ensure};
use hub_schema::{Config, private_dir};
use std::process::Command;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
pub fn root() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("HOME").context("missing HOME")?)
            .join(".cache/memcage/browsers"),
    )
}
pub fn discover(cfg: &Config, name: &str) -> Result<PathBuf> {
    let mut paths = Vec::new();
    if let Some(p) = cfg.browsers.get(name) {
        paths.push(p.clone())
    }
    paths.extend(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(name)),
    );
    paths.push(root()?.join(name));
    paths
        .into_iter()
        .find(|p| {
            p.is_file()
                && p.metadata()
                    .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
        })
        .with_context(|| format!("missing {name}, run hub setup {name} <binary>"))
}
pub fn install(name: &str, path: &Path) -> Result<()> {
    ensure!(
        matches!(name, "chrome-headless-shell" | "moli"),
        "unknown browser"
    );
    let dir = root()?;
    private_dir(&dir)?;
    ensure!(path.is_file(), "expected a local browser binary");
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    std::io::copy(&mut fs::File::open(path)?, &mut file)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o700))?;
    file.persist_noclobber(dir.join(name))?;
    Ok(())
}
pub fn command(cfg: &Config, port: u16, profile: &Path) -> Result<Command> {
    let mut cmd = Command::new(discover(cfg, "chrome-headless-shell")?.canonicalize()?);
    cmd.args([
        "--headless",
        "--no-first-run",
        "--disable-background-networking",
        "--disable-extensions",
        "--disable-sync",
        "--remote-debugging-address=127.0.0.1",
    ])
    .arg(format!("--remote-debugging-port={port}"))
    .arg(format!("--user-data-dir={}", profile.display()))
    .arg("about:blank");
    Ok(cmd)
}
pub fn sensitive(cfg: &Config, url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or("").trim_end_matches('.');
    cfg.sensitive_domains
        .iter()
        .any(|s| host.eq_ignore_ascii_case(s) || host.ends_with(&format!(".{}", s.to_lowercase())))
        || host
            .split('.')
            .any(|part| matches!(part, "auth" | "accounts" | "login" | "oauth" | "sso"))
}
