//! Verify the installed Moli binary before letting it start a CDP listener.
use crate::moli::H2_TIMEOUT;
use anyhow::{Context, Result, ensure};
use hub_capsule::lease::Job;
use hub_schema::Config;
use memcage_core::MemoryBudget;
use reqwest::Url;
use std::{
    collections::HashMap,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
};
use tokio::{io::AsyncReadExt, sync::Mutex, time::timeout};

/// Options that this build of Moli lists in its help.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Options {
    /// It can also refuse `file:` URLs and host paths itself.
    pub blocks_files: bool,
    /// The option for pages without layout, where it is not the only mode.
    pub dom: Option<&'static str>,
    /// The option for real geometry and screenshots.
    pub layout: Option<&'static str>,
}
impl Options {
    fn read(help: &str) -> Self {
        let first = |names: &[&'static str]| names.iter().copied().find(|n| supports(help, n));
        Self {
            blocks_files: supports(help, "--block-host-file-access"),
            dom: first(&["--mock"]),
            // `--layout` is another name for it in some builds.
            layout: first(&["--lazy", "--layout"]),
        }
    }
}
type Identity = (u64, u64, i64, i64);
static VERIFIED: LazyLock<Mutex<HashMap<PathBuf, (Identity, Options)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn supports(help: &str, option: &str) -> bool {
    help.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with('-') && line.split([' ', '\t', ',', '=']).any(|arg| arg == option)
    })
}
/// Read the options of this build once per binary, inside the sandbox.
pub async fn probe(cfg: &Config, binary: &Path, profile: &Path) -> Result<Options> {
    let path = binary.canonicalize()?;
    let m = path.metadata()?;
    let identity = (m.dev(), m.ino(), m.mtime(), m.mtime_nsec());
    let mut cache = VERIFIED.lock().await;
    if let Some((known, options)) = cache.get(&path)
        && *known == identity
    {
        return Ok(*options);
    }
    let mut cmd = Command::new(&path);
    cmd.args(["serve", "--help"]);
    let mut job = Job::new(
        cmd,
        "moli-help",
        // The timeout below ends it, however slowly this machine starts programs.
        MemoryBudget::with_hard_limit(cfg.moli_mb, 0),
    )?;
    job.browser(cfg, profile, false)?;
    let mut lease = job.piped(cfg)?;
    lease.stdin.take();
    let mut help = String::new();
    timeout(H2_TIMEOUT, async {
        lease
            .stdout
            .take()
            .context("missing help output")?
            .take(65537)
            .read_to_string(&mut help)
            .await?;
        lease.wait().await?.success()?;
        ensure!(
            help.len() <= 65536 && supports(&help, "--host"),
            "cannot verify moli serve --host support"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let options = Options::read(&help);
    cache.insert(path, (identity, options));
    Ok(options)
}
pub fn endpoint(raw: &str, port: u16) -> Result<()> {
    let url = Url::parse(raw)?;
    ensure!(
        url.scheme() == "ws"
            && url.host_str() == Some("127.0.0.1")
            && url.port() == Some(port)
            && port != 0
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && raw.starts_with(&format!("ws://127.0.0.1:{port}/")),
        "unexpected CDP endpoint"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_option_only() {
        assert!(supports("  -H, --host <HOST>", "--host"));
        assert!(supports("--host=127.0.0.1", "--host"));
        assert!(!supports("  --host <HOST>", "--block-host-file-access"));
        for text in [
            "--hostname NAME",
            "use --host",
            " --host-header X",
            "--port PORT",
        ] {
            assert!(!supports(text, "--host"));
        }
    }
    #[test]
    fn modes_come_from_the_help() {
        let new = "      --mock\n          Conflicts with --lazy and --realtime\n\n  -l, --lazy\n";
        let new = Options::read(new);
        assert_eq!((new.dom, new.layout), (Some("--mock"), Some("--lazy")));
        assert_eq!(Options::read("  --layout").layout, Some("--layout"));
        // An option that is only mentioned in a description does not count.
        assert_eq!(Options::read("  use --lazy").layout, None);
    }
    #[test]
    fn cdp_endpoint_must_match_listener() {
        endpoint("ws://127.0.0.1:31000/cdp", 31000).unwrap();
        for url in [
            "ws://127.0.0.1:31001/cdp",
            "ws://localhost:31000/cdp",
            "ws://0.0.0.0:31000/",
            "ws://[::1]:31000/cdp",
            "ws://user@127.0.0.1:31000/cdp",
            "ws://127.1:31000/cdp",
            "http://127.0.0.1:31000/",
        ] {
            assert!(endpoint(url, 31000).is_err());
        }
    }
}
