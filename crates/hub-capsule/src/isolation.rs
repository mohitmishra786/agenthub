//! Compose memcage's policy, cache and VM APIs without implementing a sandbox here.
use crate::lease::Job;
use anyhow::{Context, Result, ensure};
use hub_schema::Config;
use memcage_cache::mount::{CacheLease, CacheRoot};
use memcage_core::{NetworkMode, SandboxProfile, SandboxSpec, SandboxTier};
use memcage_lease::store::{Scratch, StateDir};
use memcage_microvm::{
    backend::{HOST_OVERHEAD_MB, MicroVmBackend, MsbBackend, VmMount, VmSpec},
    workspace::{CloneMethod, clone_workspace},
};
use memcage_seatbelt::{
    paths::{redirect_private, resolve},
    policy::{PolicyOptions, compile_with},
};
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Default)]
pub(crate) struct Resources {
    caches: Option<CacheLease>,
    scratch: Option<Scratch>,
}

fn options(cfg: &Config, profile: SandboxProfile) -> Result<PolicyOptions> {
    let home = PathBuf::from(env::var_os("HOME").context("HOME required for isolation")?);
    let mut opts = PolicyOptions::new(profile).with_home(&home)?;
    let state = StateDir::default_path()?;
    for file in [
        "leases.db",
        "leases.db-wal",
        "leases.db-shm",
        "leases.db-journal",
    ] {
        opts.denied_paths.push(resolve(&state.join(file))?);
    }
    if profile != SandboxProfile::Workspace {
        opts.denied_paths
            .push(resolve(&std::path::absolute(&cfg.home)?)?);
    }
    Ok(opts)
}

fn allow_sharing(opts: &PolicyOptions, path: &Path) -> Result<()> {
    let path = redirect_private(&path.canonicalize()?);
    ensure!(
        !opts
            .always_denied()
            .iter()
            .any(|p| path.starts_with(p) || p.starts_with(&path)),
        "refusing to share protected state or credentials"
    );
    Ok(())
}

fn spec(job: &Job, tier: SandboxTier) -> Result<SandboxSpec> {
    Ok(SandboxSpec {
        tier,
        command: job
            .command
            .get_program()
            .to_str()
            .context("non-UTF8 program")?
            .into(),
        args: job
            .command
            .get_args()
            .map(|arg| arg.to_str().map(str::to_owned).context("non-UTF8 argument"))
            .collect::<Result<_>>()?,
        workdir: job.workdir.clone(),
        read_only_paths: vec![],
        read_write_paths: vec![],
        budget: job.budget,
    })
}
fn binary(cmd: &Command) -> Result<PathBuf> {
    let path = Path::new(cmd.get_program());
    if path.components().count() > 1 {
        return Ok(path.canonicalize()?);
    }
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(path))
        .find(|p| p.is_file())
        .context("missing executable")?
        .canonicalize()
        .map_err(Into::into)
}

fn minimal_env(cmd: &mut Command) {
    // Remove inherited credentials before even the single-threaded helper runs.
    for (key, _) in env::vars_os() {
        if !matches!(
            key.to_str(),
            Some(
                "PATH"
                    | "HOME"
                    | "LANG"
                    | "LC_ALL"
                    | "TERM"
                    | "USER"
                    | "LOGNAME"
                    | "SHELL"
                    | "TZ"
                    | "__CF_USER_TEXT_ENCODING"
            )
        ) {
            cmd.env_remove(key);
        }
    }
}

impl Job {
    pub fn harness(&mut self, cfg: &Config) -> Result<()> {
        let profile = cfg.harness_profile.parse()?;
        ensure!(
            matches!(profile, SandboxProfile::Workspace | SandboxProfile::Build),
            "invalid harness profile"
        );
        let mut opts = options(cfg, profile)?;
        if let Some(net) = &cfg.harness_network {
            opts.network = net.parse()?;
        }
        let root = self.workdir.canonicalize()?;
        let state = StateDir::open(StateDir::default_path()?)?;
        let scratch = state.create_scratch(&self.id)?;
        let guest = cfg
            .sandbox
            .as_ref()
            .map(|_| Path::new("/var/cache/memcage"));
        if cfg.clone_workspace || guest.is_some() {
            // Both a clone and a guest mount expose a complete directory tree.
            opts.denied_paths
                .push(resolve(&std::path::absolute(&cfg.home)?)?);
            allow_sharing(&opts, &root)?;
            for sensitive in [".ssh", ".aws", ".gnupg", "Library/Keychains"] {
                ensure!(
                    !root.join(sensitive).try_exists()?,
                    "refusing a credential-containing workspace"
                );
            }
            self.command.env_remove("AGENTHUB_CONTROL");
        }
        let caches = CacheRoot::open(&CacheRoot::default_path()?)?.acquire(&root, guest)?;
        if cfg.clone_workspace {
            let copy = scratch.path().join("workspace");
            if clone_workspace(&root, &copy)? == CloneMethod::Copied {
                eprintln!("APFS CoW unavailable. Copied workspace into private scratch.");
            }
            self.workdir = copy;
        }
        if let Some(image) = &cfg.sandbox {
            let mut spec = spec(self, SandboxTier::MicroVm)?;
            spec.read_write_paths.push(self.workdir.clone());
            let mut vm = VmSpec::new(&spec, image)?;
            vm.network = cfg.sandbox_network.parse()?;
            for m in caches.mounts() {
                allow_sharing(&opts, &m.host_path)?;
                vm.mounts.push(VmMount {
                    host_path: m.host_path.clone(),
                    guest_path: m.sandbox_path.clone(),
                    writable: true,
                });
                for (name, path) in m.environment() {
                    vm.env
                        .push((name.into(), path.to_str().context("non-UTF8 mount")?.into()));
                }
            }
            self.budget.hard_limit_mb = self
                .budget
                .hard_limit_mb
                .checked_add(HOST_OVERHEAD_MB)
                .context("invalid guest budget")?;
            self.budget.soft_limit_mb += HOST_OVERHEAD_MB;
            self.command = MsbBackend::locate()?.command(&vm)?;
        } else {
            let mut spec = spec(self, SandboxTier::NativeSeatbelt)?;
            spec.read_write_paths.push(resolve(&self.workdir)?);
            spec.read_only_paths.push(resolve(&binary(&self.command)?)?);
            let tmp = scratch.subdirectory("tmp")?;
            self.command.current_dir(&self.workdir);
            if profile == SandboxProfile::Build {
                minimal_env(&mut self.command);
                self.command.env_remove("AGENTHUB_CONTROL");
            } else if !cfg.clone_workspace {
                // Trusted harness hooks and stdio MCP need the hub's application state.
                spec.read_write_paths
                    .push(resolve(&std::path::absolute(&cfg.home)?)?);
                spec.read_only_paths.push(resolve(&env::current_exe()?)?);
            }
            self.command.env("TMPDIR", &tmp);
            spec.read_write_paths.push(resolve(&tmp)?);
            for path in &cfg.harness_read {
                spec.read_only_paths.push(resolve(path)?);
            }
            for path in &cfg.harness_write {
                spec.read_write_paths.push(resolve(path)?);
            }
            for m in caches.mounts() {
                spec.read_write_paths.push(resolve(&m.host_path)?);
                for (name, path) in m.environment() {
                    let selected = env::var_os(name)
                        .map(PathBuf::from)
                        .unwrap_or_else(|| path.into());
                    self.command.env(name, &selected);
                    if selected != path {
                        spec.read_write_paths
                            .push(resolve(&std::path::absolute(&selected)?)?);
                    }
                }
            }
            if cfg!(target_os = "macos") {
                self.policy = compile_with(&spec, &opts)?;
            }
        }
        self.resources.caches = Some(caches);
        self.resources.scratch = Some(scratch);
        Ok(())
    }

    pub fn browser(&mut self, cfg: &Config, profile: &Path, remote: bool) -> Result<()> {
        ensure!(
            cfg!(target_os = "macos") || cfg.mock_browser,
            "Seatbelt UnsupportedPlatform: real browser launch refused"
        );
        let mut opts = options(cfg, SandboxProfile::GuiTier4)?;
        opts.network = if remote {
            cfg.browser_network.parse()?
        } else {
            NetworkMode::Localhost
        };
        if remote {
            ensure!(
                opts.network == NetworkMode::Allow,
                "remote browser access requires browser_network = \"allow\""
            );
        }
        let program = binary(&self.command)?;
        let mut spec = spec(self, SandboxTier::NativeSeatbelt)?;
        spec.read_only_paths.push(resolve(&program)?);
        if cfg.mock_browser {
            spec.read_only_paths.push(resolve(&env::current_exe()?)?);
        }
        let profile = profile.canonicalize()?;
        let tmp = profile.join("tmp");
        hub_schema::private_dir(&tmp)?;
        spec.workdir = profile.clone();
        spec.read_write_paths.push(resolve(&profile)?);
        minimal_env(&mut self.command);
        self.command
            .current_dir(&profile)
            .env("TMPDIR", &tmp)
            .env("MEMCAGE_PROFILE_DIR", &profile)
            .env("HOME", &profile);
        if cfg!(target_os = "macos") {
            self.policy = compile_with(&spec, &opts)?;
        }
        Ok(())
    }
}
