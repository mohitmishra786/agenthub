//! Read-only diagnostics. Never call Config::load, Store::open, keychain helpers or vendor tools.
use anyhow::{Result, ensure};
use hub_adapters::discovery;
use hub_schema::Config;
use hub_store::rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{ErrorKind, Read},
    net::{SocketAddr, TcpStream},
    os::unix::fs::PermissionsExt,
    path::Path,
    time::Duration,
};

#[derive(Default)]
struct Report {
    checks: Vec<Value>,
    errors: bool,
}
impl Report {
    fn add(&mut self, name: &str, status: &str, detail: &str, remediation: &str) {
        self.errors |= status == "error";
        self.checks
            .push(json!({"name":name,"status":status,"detail":detail,"remediation":remediation}));
    }
    fn optional(&mut self, name: &str, present: bool, hint: &str) {
        if present {
            self.add(name, "ok", "present", "")
        } else {
            self.add(name, "warning", "absent", hint)
        }
    }
    fn probe<T>(&mut self, name: &str, result: memcage_core::Result<T>, success: &str) {
        match result {
            Ok(_) => self.add(name, "ok", success, ""),
            Err(memcage_core::MemcageError::UnsupportedPlatform) => self.unsupported(name),
            Err(_) => self.add(
                name,
                "error",
                "Live runtime probe failed",
                "Check process inspection permissions and the OS version.",
            ),
        }
    }
    fn unsupported(&mut self, name: &str) {
        self.add(
            name,
            "warning",
            "UnsupportedPlatform",
            "Use macOS for native isolation and memory enforcement.",
        )
    }
    fn runtime(&mut self) {
        use memcage_lease::process;
        use memcage_watchdog::{footprint, pressure};
        let identity = process::current().and_then(|_| process::boot_id());
        self.probe(
            "memcage",
            identity,
            "memcage v0.1.0 POSIX leases active. Process and boot identity verified.",
        );
        self.probe(
            "memcage.ri_phys_footprint",
            footprint::phys_footprint_bytes(std::process::id() as i32),
            "Active. Live physical footprint query passed.",
        );
        self.probe(
            "memcage.pressure",
            pressure::current_level(),
            "Active. Live VM pressure query passed.",
        );
        if cfg!(target_os = "macos") {
            self.add(
                "memcage.seatbelt",
                "ok",
                "Native policies enabled. Applied at launch only.",
                "",
            );
            self.add("memcage.clonefile","ok","APFS clonefile enabled. Volume support checked on clone, with ordinary-copy fallback.","");
        } else {
            self.unsupported("memcage.seatbelt");
            self.add(
                "memcage.clonefile",
                "warning",
                "UnsupportedPlatform. Ordinary copies enabled.",
                "Use APFS on macOS for copy-on-write.",
            );
        }
        self.optional(
            "memcage.msb",
            memcage_microvm::backend::MsbBackend::locate().is_ok(),
            "Install msb or set MEMCAGE_MSB and provide an OCI image for --sandbox.",
        );
    }
    fn storage(&mut self, home: &Path) {
        match home.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.add(
                    "permissions",
                    "warning",
                    "No data directory yet",
                    "Run hub daemon to initialize storage.",
                );
            }
            Ok(m) if m.is_dir() => {
                if permissions(home).is_ok() {
                    self.add("permissions", "ok", "Private state directory and files", "")
                } else {
                    self.add("permissions","error","Unsafe or unreadable state","Check ownership, remove symlinks and use 0700 for directories and 0600 for files.")
                }
            }
            _ => {
                self.add(
                    "permissions",
                    "error",
                    "Invalid data directory",
                    "Select a real, accessible directory with AGENTHUB_HOME.",
                );
                return;
            }
        }
        let file = home.join("state.db");
        match file.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.add(
                    "sqlite",
                    "warning",
                    "No database yet",
                    "Run hub daemon to create the WAL and FTS5 index.",
                );
            }
            Ok(m) if m.is_file() => {
                let wal = home
                    .join("state.db-wal")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() > 32);
                match inspect_db(&file) {
                    Ok(()) if !wal => {
                        self.add("sqlite", "ok", "WAL, quick_check and FTS5 query passed", "")
                    }
                    result if wal => self.add(
                        "sqlite",
                        "warning",
                        if result.is_ok() {
                            "WAL active. Only the checkpointed WAL/FTS5 snapshot was verified."
                        } else {
                            "WAL active. Checkpointed snapshot could not be verified."
                        },
                        "Recheck after the last writer closes.",
                    ),
                    _ => self.add(
                        "sqlite",
                        "error",
                        "WAL or SQLite/FTS5 health check failed",
                        "Back up state and check the database and FTS5 index offline.",
                    ),
                }
            }
            _ => self.add(
                "sqlite",
                "error",
                "Invalid database path",
                "Check state.db permissions and file type.",
            ),
        }
    }
    fn tools(&mut self, cfg: &Config) {
        let paths = env::var_os("PATH").unwrap_or_default();
        let installed = |tool: &str| {
            env::split_paths(&paths).any(|dir| {
                dir.join(tool)
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
        };
        for tool in ["git", "jj"] {
            self.optional(
                &format!("vcs.{tool}"),
                installed(tool),
                "Install this VCS if needed and check PATH.",
            );
        }
        for h in discovery::HARNESSES {
            self.optional(
                &format!("cli.{}", h.name()),
                installed(h.name()),
                "Install this harness if needed and check PATH.",
            );
            let found = discovery::roots(cfg, h).iter().any(|p| {
                p.symlink_metadata()
                    .is_ok_and(|m| m.is_file() || m.is_dir())
            });
            self.optional(
                &format!("logs.{}", h.name()),
                found,
                "Run the harness or check [logs] and the vendor home override.",
            );
        }
        for browser in ["moli", "chrome-headless-shell"] {
            self.optional(
                &format!("browser.{browser}"),
                hub_web::chrome::discover(cfg, browser).is_ok(),
                &format!("Use hub setup {browser} <binary> with a trusted build."),
            );
        }
        for provider in &cfg.providers {
            if provider.is_empty()
                || !provider
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                self.add(
                    "provider",
                    "error",
                    "Invalid provider name",
                    "Check providers in config.toml.",
                );
                continue;
            }
            let var = format!("{}_API_KEY", provider.to_ascii_uppercase());
            self.optional(
                &format!("env.{var}"),
                env::var_os(&var).is_some_and(|v| !v.is_empty()),
                "Set this variable to enable the search provider.",
            );
        }
    }
    fn port(&mut self, addr: SocketAddr) {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(250)) {
            Ok(_) => self.add(
                "otlp",
                "ok",
                &format!("{addr} has a listener. Service identity is unverified."),
                "",
            ),
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => self.add(
                "otlp",
                "ok",
                &format!("{addr} has no listener and appears available."),
                "Run hub daemon to receive telemetry.",
            ),
            Err(_) => self.add(
                "otlp",
                "error",
                "Loopback listener status unavailable",
                &format!("Check local access to {addr}."),
            ),
        }
    }
}

fn permissions(dir: &Path) -> Result<()> {
    ensure!(
        dir.symlink_metadata()?.permissions().mode() & 0o7777 == 0o700,
        "directory mode"
    );
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let m = path.symlink_metadata()?;
        if m.is_dir() {
            permissions(&path)?;
        } else {
            ensure!(
                m.is_file() && m.permissions().mode() & 0o7777 == 0o600,
                "file mode"
            );
        }
    }
    Ok(())
}

fn inspect_db(path: &Path) -> Result<()> {
    // Immutable connections ignore the WAL and report 'delete' for journal_mode.
    // Read SQLite's persistent WAL format bytes directly. No sidecars are created.
    let mut header = [0; 20];
    fs::File::open(path)?.read_exact(&mut header)?;
    ensure!(
        &header[..16] == b"SQLite format 3\0" && header[18..] == [2, 2],
        "expected WAL"
    );
    let mut uri = String::from("file:");
    use std::fmt::Write;
    for b in path.canonicalize()?.as_os_str().as_encoded_bytes() {
        if *b == b'/' {
            uri.push('/')
        } else {
            write!(uri, "%{b:02X}")?;
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    let db = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")?;
    ensure!(
        db.query_row("PRAGMA quick_check(1)", [], |r| r.get::<_, String>(0))? == "ok",
        "database check failed"
    );
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM search WHERE search MATCH 'agenthub')",
        [],
        |_| Ok(()),
    )?;
    Ok(())
}

pub fn run(as_json: bool) {
    let mut report = Report::default();
    let cfg = Config::location().and_then(|home| {
        report.storage(&home);
        ensure!(
            !report.errors || home.symlink_metadata()?.is_dir(),
            "unsafe directory"
        );
        let cfg = Config::inspect(home)?;
        use memcage_core::{NetworkMode, SandboxProfile};
        ensure!(
            matches!(
                cfg.harness_profile.parse()?,
                SandboxProfile::Workspace | SandboxProfile::Build
            ),
            "invalid profile"
        );
        if let Some(net) = &cfg.harness_network {
            net.parse::<NetworkMode>()?;
        }
        ensure!(
            matches!(
                cfg.sandbox_network.parse()?,
                NetworkMode::Deny | NetworkMode::Allow
            ),
            "invalid guest network"
        );
        ensure!(
            matches!(
                cfg.browser_network.parse()?,
                NetworkMode::Localhost | NetworkMode::Allow
            ),
            "invalid browser network"
        );
        Ok(cfg)
    });
    match &cfg {
        Ok(_) => report.add(
            "config",
            "ok",
            "Configuration parsed or defaults available",
            "",
        ),
        Err(_) => report.add(
            "config",
            "error",
            "Cannot inspect configuration",
            "Check AGENTHUB_HOME, config.toml and environment overrides.",
        ),
    }
    let cfg = cfg.unwrap_or_default();
    report.tools(&cfg);
    report.port(hub_ingest::otlp_address(cfg.otlp_port).into());
    report.runtime();
    if as_json {
        println!(
            "{}",
            json!({"version":1,"ok":!report.errors,"checks":report.checks})
        );
    } else {
        for check in report.checks {
            println!(
                "[{}] {}  {} {}",
                check["status"].as_str().unwrap(),
                check["name"].as_str().unwrap(),
                check["detail"].as_str().unwrap(),
                check["remediation"].as_str().unwrap()
            );
        }
    }
    if report.errors {
        std::process::exit(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listener_probe_does_not_send_data_or_claim_service_identity() -> Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut report = Report::default();
        report.port(listener.local_addr()?);
        assert_eq!(report.checks[0]["status"], "ok");
        assert!(
            report.checks[0]["detail"]
                .as_str()
                .unwrap()
                .contains("unverified")
        );
        // The probe has connected, so this accept cannot wait forever. macOS would pass
        // a nonblocking mode on to the socket and make the read race with the close.
        let (mut socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(Duration::from_secs(1)))?;
        assert_eq!(socket.read(&mut [0; 32])?, 0);
        Ok(())
    }
}
