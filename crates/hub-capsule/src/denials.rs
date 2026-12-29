//! Finds out what a sandbox refused, to explain why an agent failed. The rules of
//! every agent carry its lease ID, which the kernel repeats in the system log.
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

/// The log can be slow, and an explanation is not worth a long wait.
const LIMIT: Duration = Duration::from_secs(6);
/// Profiles of browsers. Agents look for extensions there, and nobody should allow it.
const BROWSERS: &[&str] = &[
    "/Library/Application Support/Google/Chrome",
    "/Library/Application Support/Chromium",
    "/Library/Application Support/BraveSoftware",
    "/Library/Application Support/Microsoft Edge",
    "/Library/Application Support/Arc",
    "/Library/Application Support/Vivaldi",
];
/// Folders whose protection no setting can lift.
const SECRETS: &[&str] = &["/.ssh", "/.aws", "/.gnupg", "/Library/Keychains"];

/// `listed` is about agents that only reach a proxy.
pub(crate) fn explain(id: &str, seconds: u64, skills: &[PathBuf], listed: bool) -> Vec<String> {
    if !cfg!(target_os = "macos") || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return vec![];
    }
    let child = Command::new("/usr/bin/log")
        .args(["show", "--style", "compact", "--last"])
        .arg(format!("{}s", seconds.clamp(5, 120)))
        .args(["--predicate"])
        .arg(format!(
            "sender == \"Sandbox\" AND eventMessage CONTAINS \"{id}\""
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return vec![];
    };
    let Some(mut stdout) = child.stdout.take() else {
        return vec![];
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout, &mut text);
        let _ = tx.send(text);
    });
    let text = rx.recv_timeout(LIMIT).unwrap_or_default();
    let _ = child.kill();
    let _ = child.wait();
    summarize(&text, skills, listed)
}
/// The most telling denials as advice. Most programs also try things that they do
/// not need, so services and attributes are left out.
fn summarize(log: &str, skills: &[PathBuf], listed: bool) -> Vec<String> {
    let mut found: Vec<(u8, String)> = vec![];
    for line in log.lines() {
        let Some((process, rest)) = line
            .split_once("Sandbox: ")
            .and_then(|(_, rest)| rest.split_once(" deny("))
        else {
            continue;
        };
        let process = process.split('(').next().unwrap_or_default();
        let Some((operation, target)) = rest
            .split_once(") ")
            .map(|(_, rest)| rest.split_once(' ').unwrap_or((rest, "")))
        else {
            continue;
        };
        let target = target.trim();
        let secret = SECRETS
            .iter()
            .any(|s| target.ends_with(s) || target.contains(&format!("{s}/")));
        let (rank, text) = if listed && operation.starts_with("network") && target.starts_with('/')
        {
            // Sockets of services, such as the one that looks up names.
            continue;
        } else if listed && target.starts_with("local:") {
            (
                1,
                format!(
                    "the sandbox denied {process} a local port ({target}). Name the port in allow_hosts, as in localhost:3000"
                ),
            )
        } else if listed && operation.starts_with("network") {
            (
                1,
                format!(
                    "the sandbox denied {process} a direct connection ({target}). With --net allowlist, programs have to use the proxy in HTTPS_PROXY"
                ),
            )
        } else if operation.starts_with("network") {
            (
                1,
                format!(
                    "the sandbox denied {process} the network ({target}). Use --net allow if it should have it"
                ),
            )
        } else if target.contains("com.apple.SecurityServer") {
            (
                4,
                format!(
                    "the sandbox denied {process} the Keychain, which only subscription logins may use"
                ),
            )
        } else if target.ends_with("/opencode/service.json") {
            (
                0,
                "this command needs the background service of OpenCode, which runs outside the sandbox. Run it without ah".into(),
            )
        } else if secret && operation.starts_with("file") {
            (
                3,
                format!(
                    "the sandbox denied {process} access to {target}, which is always protected"
                ),
            )
        } else if operation.starts_with("file-read-metadata")
            || target.ends_with("/.CFUserTextEncoding")
            || target == "/dev"
            || BROWSERS.iter().any(|b| target.contains(b))
            // Every use of the Keychain tries this and works without it.
            || target.starts_with("/private/var/db/mds/")
        {
            continue;
        } else if operation.starts_with("process-exec") {
            (
                0,
                format!("the sandbox denied starting {target}. Allow its folder with --allow-read"),
            )
        } else if operation.starts_with("file-write")
            && skills.iter().any(|dir| Path::new(target).starts_with(dir))
        {
            (
                1,
                format!(
                    "the sandbox denied {process} writing {target}. Agents cannot change skills. Do it without ah, or with --no-sandbox"
                ),
            )
        } else if operation.starts_with("file-write") {
            (
                2,
                format!(
                    "the sandbox denied {process} writing {target}. Allow the folder with --add-dir"
                ),
            )
        } else if operation.starts_with("file-read") {
            (
                2,
                format!(
                    "the sandbox denied {process} reading {target}. Allow it with --allow-read, or with harness_read in config.toml"
                ),
            )
        } else {
            continue;
        };
        if !found.iter().any(|(_, old)| *old == text) {
            found.push((rank, text));
        }
    }
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().take(3).map(|(_, text)| text).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn denials_become_advice() {
        let log = "\
Timestamp               Ty Process[PID:TID]
2026-12-29 15:33:27 E  kernel[0:1] (Sandbox) Sandbox: ls(12) deny(1) file-read-metadata /Users/me/x
id
2026-12-29 15:33:27 E  kernel[0:1] (Sandbox) Sandbox: cat(12) deny(1) file-read-data /Users/me/My notes/a
2026-12-29 15:33:27 E  kernel[0:1] (Sandbox) 1 duplicate report for Sandbox: cat(12) deny(1) file-read-data /Users/me/My notes/a
2026-12-29 15:33:27 E  kernel[0:1] (Sandbox) Sandbox: node(12) deny(1) mach-lookup com.apple.analyticsd
2026-12-29 15:33:27 E  kernel[0:1] (Sandbox) Sandbox: cat(12) deny(1) file-read-data /Users/me/.ssh/id
2026-12-29 15:33:27 E  kernel[0:1] (Sandbox) Sandbox: curl(12) deny(1) network-outbound *:443
2026-12-29 15:33:27 E  kernel[0:1] (Sandbox) Sandbox: security(12) deny(1) file-read-data /private/var/db/mds/messages/501/se_SecurityMessages
2026-12-29 15:33:27 E  kernel[0:1] (Sandbox) Sandbox: 2.1.355(12) deny(1) file-read-data /dev
2026-12-29 15:33:27 E  kernel[0:1] (Sandbox) Sandbox: 2.1.355(12) deny(1) file-read-data /Users/me/Library/Application Support/Google/Chrome
";
        let advice = summarize(log, &[], false);
        assert_eq!(advice.len(), 3, "{advice:?}");
        assert!(!format!("{advice:?}").contains("2.1.355"));
        assert!(advice[0].contains("curl") && advice[0].contains("--net allow"));
        assert!(advice[1].contains("/Users/me/My notes/a") && advice[1].contains("--allow-read"));
        assert!(advice[2].contains(".ssh/id") && advice[2].contains("always protected"));
        assert!(summarize("", &[], true).is_empty());
    }
}
