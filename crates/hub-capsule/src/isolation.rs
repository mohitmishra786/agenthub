//! Compose memcage's policy, cache and VM APIs without implementing a sandbox here.
use crate::egress::Proxy;
use crate::skills::Made;
use crate::{
    lease::{self, Job},
    preset::{self, Launch, Reach},
};
use anyhow::{Context, Result, ensure};
use hub_schema::Config;
use hub_store::Run;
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
    slot: Option<std::fs::File>,
    made: Made,
    pub(crate) proxy: Option<Proxy>,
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
    opts.denied_paths
        .push(resolve(&std::path::absolute(&cfg.home)?)?);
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

fn minimal_env(cmd: &mut Command, keep: &[&str]) {
    // Remove inherited credentials before even the single-threaded helper runs.
    for (key, _) in env::vars_os() {
        if !key.to_str().is_some_and(|k| keep.contains(&k))
            && !matches!(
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
            )
        {
            cmd.env_remove(key);
        }
    }
}

/// Marks the denials of this policy in the system log, so that a failure can name
/// its cause.
fn tagged(policy: &str, id: &str) -> String {
    let mut out = String::with_capacity(policy.len() * 2);
    for line in policy.lines() {
        match line.strip_suffix(')') {
            Some(rule) if line.starts_with("(deny ") => {
                out.push_str(&format!("{rule} (with message \"{id}\"))"))
            }
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

impl Job {
    pub fn harness(&mut self, cfg: &Config, launch: &Launch) -> Result<()> {
        self.resources.slot = Some(lease::slot(cfg)?);
        self.run = Run {
            kind: "agent",
            name: launch.harness.name.clone(),
            project: Some(hub_trace::repo(&self.workdir)),
            account: Some((launch.account.mode, launch.account.profile.clone())),
            depth: cfg.depth,
        };
        lease::warn_about_memory(cfg);
        if cfg.unconfined {
            ensure!(
                cfg.sandbox.is_none() && !cfg.clone_workspace && cfg.harness_network.is_none(),
                "--no-sandbox excludes --sandbox, --clone and --net"
            );
            preset::environment(&mut self.command, cfg, launch);
            let state = StateDir::open(StateDir::default_path()?)?;
            self.resources.scratch = Some(state.create_scratch(&self.id)?);
            return Ok(());
        }
        let profile = cfg.harness_profile.parse()?;
        ensure!(
            matches!(profile, SandboxProfile::Workspace | SandboxProfile::Build),
            "invalid harness profile"
        );
        let mut opts = options(cfg, profile)?;
        let reach = preset::network(cfg, launch.harness)?;
        opts.network = match reach {
            Reach::Native(mode) => mode,
            Reach::Listed => NetworkMode::Deny,
        };
        let folder = self.workdir.canonicalize()?;
        let root = if cfg!(target_os = "macos") || cfg.sandbox.is_some() || cfg.clone_workspace {
            preset::project(&folder)?
        } else {
            folder.clone()
        };
        let state = StateDir::open(StateDir::default_path()?)?;
        let scratch = state.create_scratch(&self.id)?;
        let guest = cfg
            .sandbox
            .as_ref()
            .map(|_| Path::new("/var/cache/memcage"));
        if cfg.clone_workspace || guest.is_some() {
            // Both a clone and a guest mount expose a complete directory tree.
            allow_sharing(&opts, &root)?;
            for sensitive in [".ssh", ".aws", ".gnupg", "Library/Keychains"] {
                ensure!(
                    !root.join(sensitive).try_exists()?,
                    "refusing a credential-containing workspace"
                );
            }
        }
        let caches = CacheRoot::open(&CacheRoot::default_path()?)?.acquire(&root, guest)?;
        if cfg.clone_workspace {
            let copy = scratch.path().join("workspace");
            if clone_workspace(&root, &copy)? == CloneMethod::Copied {
                hub_schema::notice("APFS CoW unavailable. Copied workspace into private scratch.");
            }
            self.workdir = copy.join(folder.strip_prefix(&root).unwrap_or(Path::new("")));
            self.project = copy;
        } else {
            self.project = root;
        }
        if let Some(image) = &cfg.sandbox {
            ensure!(
                reach != Reach::Listed || cfg.sandbox_network == "deny",
                "the allowlist does not work in a guest. Use sandbox_network = \"deny\", or no --sandbox"
            );
            let mut spec = spec(self, SandboxTier::MicroVm)?;
            spec.read_write_paths.push(self.project.clone());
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
            let mut access = if cfg!(target_os = "macos") {
                preset::access(
                    cfg,
                    launch,
                    &resolve(&self.project)?,
                    &resolve(&self.workdir)?,
                )?
            } else {
                Default::default()
            };
            spec.read_only_paths.extend(preset::program(&self.command)?);
            spec.read_only_paths.push(resolve(&env::current_exe()?)?);
            spec.read_only_paths.extend(access.read);
            spec.read_write_paths.extend(access.write);
            opts.denied_paths.extend(access.deny);
            let tmp = scratch.subdirectory("tmp")?;
            self.command.current_dir(&self.workdir);
            if profile == SandboxProfile::Build {
                minimal_env(&mut self.command, preset::LOCATIONS);
            }
            preset::environment(&mut self.command, cfg, launch);
            if reach == Reach::Listed {
                let hosts = preset::hosts(cfg, launch.harness, launch.account);
                let proxy = Proxy::open(cfg, &launch.harness.name, hosts)?;
                self.command.envs(proxy.environment());
                access.rules.push_str(&proxy.rules());
                access
                    .rules
                    .push_str(preset::local_rules(cfg, launch.harness));
                self.resources.proxy = Some(proxy);
            }
            self.command.env("TMPDIR", &tmp);
            spec.read_write_paths.push(resolve(&tmp)?);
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
                let policy = compile_with(&spec, &opts)? + &access.rules;
                self.policy = tagged(&policy, &self.id);
                self.skills = access.skills;
                self.resources.made = Made::new(&access.missing)?;
            }
        }
        self.resources.caches = Some(caches);
        self.resources.scratch = Some(scratch);
        Ok(())
    }

    /// A file that only this command can read. It goes away with the command.
    pub fn private_file(&self, name: &str, text: &str) -> Result<PathBuf> {
        let scratch = self.resources.scratch.as_ref();
        let path = scratch
            .context("no private folder")?
            .subdirectory("tmp")?
            .join(name);
        hub_schema::cache_write(&path, text.as_bytes())?;
        Ok(path)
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
        let program = resolve(&program)?;
        // Chrome needs the files that are installed next to it.
        spec.read_only_paths.push(match program.parent() {
            Some(dir) if dir.join("icudtl.dat").is_file() => dir.into(),
            _ => program,
        });
        if cfg.mock_browser {
            spec.read_only_paths.push(resolve(&env::current_exe()?)?);
        }
        let profile = profile.canonicalize()?;
        let tmp = profile.join("tmp");
        hub_schema::private_dir(&tmp)?;
        spec.workdir = profile.clone();
        spec.read_write_paths.push(resolve(&profile)?);
        minimal_env(&mut self.command, &[]);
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
