//! Read-only diagnostics. Never call Config::load, Store::open, keychain helpers or vendor tools.
use anyhow::{Result, ensure};
use hub_adapters::discovery;
use hub_schema::{Config, HarnessKind};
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
            "memcage v0.1.1 POSIX leases active. Process and boot identity verified.",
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
            Ok(m) if m.is_file() => match inspect_db(&file) {
                Ok(source) => self.add(
                    "sqlite",
                    "ok",
                    &format!("WAL, quick_check and FTS5 query passed ({source})"),
                    "",
                ),
                Err(_) => self.add(
                    "sqlite",
                    "error",
                    "WAL or SQLite/FTS5 health check failed",
                    "Back up state and check the database and FTS5 index offline.",
                ),
            },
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
            let agy = h == HarnessKind::GeminiCli && installed("agy");
            if agy && !installed(h.name()) {
                self.add("cli.gemini", "ok", "present as Antigravity (agy)", "");
            } else {
                self.optional(
                    &format!("cli.{}", h.name()),
                    installed(h.name()),
                    "Install this harness if needed and check PATH.",
                );
            }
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
    /// Reads settings only. `ah auth status` also asks the vendors' programs.
    fn accounts(&mut self, cfg: &Config) {
        let project = env::current_dir().unwrap_or_default();
        for h in discovery::HARNESSES {
            let name = format!("auth.{}", h.name());
            let profile = cfg.auth.default.get(h.name());
            if let Some(profile) = profile.filter(|p| *p != "subscription") {
                self.add(&name, "ok", &format!("API key of profile {profile}"), "");
                continue;
            }
            let conflicts = hub_acp::accounts::conflicts(h, &project);
            if conflicts.is_empty() {
                self.add(&name, "ok", "Subscription or login of the harness", "");
            } else {
                self.add(
                    &name,
                    "warning",
                    &conflicts.join(". "),
                    "Remove the setting to use the subscription, or choose an account with --profile.",
                );
            }
        }
    }
    /// Names and counts only. Nothing of a skill or a server is started.
    fn skills(&mut self, cfg: &Config, project: &Path) {
        let Ok(v) = hub_capsule::skills::list(cfg, project) else {
            self.add(
                "skills",
                "warning",
                "Cannot look for skills",
                "Check HOME and [skills] in config.toml.",
            );
            return;
        };
        let rows = v["skills"].as_array().map_or(&[][..], Vec::as_slice);
        for h in discovery::HARNESSES {
            let mine = rows.iter().filter(|r| {
                r["agents"]
                    .as_array()
                    .is_some_and(|a| a.contains(&json!(h.name())))
            });
            let (ready, other): (Vec<_>, Vec<_>) = mine.partition(|r| r["state"] == "ready");
            let name = format!("skills.{}", h.name());
            let mut detail = format!("{} readable, none writable", ready.len());
            if other.is_empty() {
                self.add(&name, "ok", &detail, "");
                continue;
            }
            let names: Vec<_> = other.iter().filter_map(|r| r["name"].as_str()).collect();
            detail.push_str(&format!(", {} not open: {}", other.len(), names.join(", ")));
            self.add(
                &name,
                "warning",
                &detail,
                "Run ah skills list to see the reasons.",
            );
        }
    }
    fn servers(&mut self, cfg: &Config, project: &Path) {
        use hub_acp::servers::{Kind, advice, configured, short};
        for h in discovery::HARNESSES {
            for s in configured(cfg, h.name(), h, project) {
                let name = format!("mcp.{}.{}", h.name(), s.name);
                let own = cfg.presets.get(h.name()).and_then(|p| p.network.as_deref());
                let network = cfg.harness_network.as_deref().or(own).unwrap_or("allow");
                match (&s.kind, &s.closed) {
                    (Kind::Remote, _) if network == hub_schema::egress::MODE => self.add(
                        &name,
                        "warning",
                        "Remote server, and the network of the agent is allowlist",
                        "Run ah sandbox allow --host with the host of this server, unless it is open.",
                    ),
                    (Kind::Remote, _) if network != "allow" => self.add(
                        &name,
                        "warning",
                        &format!("Remote server, and the network of the agent is {network}"),
                        "Use --net allow for this harness.",
                    ),
                    (Kind::Remote, _) => self.add(&name, "ok", "Remote server, network open", ""),
                    (Kind::Program(_), _) if s.missing => self.add(
                        &name,
                        "warning",
                        "The program is not installed",
                        "Check the settings of the harness and PATH.",
                    ),
                    (Kind::Program(p), Some(dir)) => self.add(
                        &name,
                        "warning",
                        &format!("{p} runs in the sandbox without access to {}", short(dir)),
                        &format!("{}, if it needs its login.", advice(dir)),
                    ),
                    (Kind::Program(p), None) => {
                        self.add(&name, "ok", &format!("{p} runs in the sandbox"), "")
                    }
                }
            }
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
        let m = match path.symlink_metadata() {
            // A running daemon packs blobs and replaces files.
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            m => m?,
        };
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

/// Check a database that may be in use, without changing a file of it. Returns
/// what was read.
fn inspect_db(path: &Path) -> Result<&'static str> {
    // Read SQLite's persistent WAL format bytes directly.
    let mut header = [0; 20];
    fs::File::open(path)?.read_exact(&mut header)?;
    ensure!(
        &header[..16] == b"SQLite format 3\0" && header[18..] == [2, 2],
        "expected WAL"
    );
    let sidecar = |suffix: &str| {
        let file = path.with_file_name(format!("state.db-{suffix}"));
        file.symlink_metadata().ok().filter(|m| m.is_file())
    };
    match (sidecar("wal"), sidecar("shm")) {
        // The index is opened read-only as well. SQLite then takes its locks
        // without writing, and builds a private index if no writer is alive.
        (Some(_), Some(_)) => {
            query(path, "mode=ro&readonly_shm=1")?;
            Ok("including the WAL")
        }
        // Without the index file, SQLite would have to create it here.
        (Some(wal), None) if wal.len() > 0 => {
            let copy = hub_adapters::snapshot::capture(path)?;
            query(&copy.path().join("snapshot.db"), "mode=rw")?;
            Ok("in a private copy with the WAL")
        }
        _ => {
            query(path, "mode=ro&immutable=1")?;
            Ok("no WAL to read")
        }
    }
}
fn query(path: &Path, options: &str) -> Result<()> {
    let mut uri = String::from("file:");
    use std::fmt::Write;
    for b in path.canonicalize()?.as_os_str().as_encoded_bytes() {
        if *b == b'/' {
            uri.push('/')
        } else {
            write!(uri, "%{b:02X}")?;
        }
    }
    uri.push('?');
    uri.push_str(options);
    let access = if options.starts_with("mode=ro") {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let db = Connection::open_with_flags(uri, access | OpenFlags::SQLITE_OPEN_URI)?;
    db.busy_timeout(Duration::from_secs(3))?;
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
            net.parse::<hub_capsule::preset::Reach>()?;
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
    report.accounts(&cfg);
    if let Ok(inside) = env::current_dir() {
        let project = hub_capsule::preset::project(&inside).unwrap_or_else(|_| inside.clone());
        report.skills(&cfg, &inside);
        report.servers(&cfg, &project);
    }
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
