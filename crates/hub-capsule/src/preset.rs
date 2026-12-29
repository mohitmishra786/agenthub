//! What each harness needs beyond the project, as small as possible. Everything else
//! in the home directory stays closed, and so does the state of the hub.
use anyhow::{Context, Result, ensure};
use hub_schema::{Account, AuthMode, Config, Harness, HarnessKind, auth::BILLING};
use memcage_core::NetworkMode;
use memcage_seatbelt::paths::{redirect_private, resolve};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Variables that move the folders of a harness.
pub(crate) const LOCATIONS: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "GEMINI_CLI_HOME",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
];
/// Marks of the agent that started the hub. They would make its child believe that it
/// is part of that session.
const SESSION: &[&str] = &[
    "AI_AGENT",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "SSH_AUTH_SOCK",
];
const SESSION_PREFIXES: &[&str] = &[
    "CLAUDE_CODE_CHILD_",
    "CLAUDE_CODE_MESSAGING_",
    "CLAUDE_CODE_SESSION_",
];

/// One start of an agent.
pub struct Launch<'a> {
    pub harness: &'a Harness,
    pub account: &'a Account,
    /// Address that the agent reaches the hub at.
    pub relay: Option<&'a str>,
}
#[derive(Debug, Default)]
pub(crate) struct Access {
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    pub deny: Vec<PathBuf>,
    /// Rules that memcage cannot express. They come last and decide.
    pub rules: String,
    /// Skills that the agent must not change.
    pub skills: Vec<PathBuf>,
    /// Folders that the agent uses and must not create itself.
    pub missing: Vec<PathBuf>,
}

pub(crate) fn home() -> Result<PathBuf> {
    let home = env::var_os("HOME").filter(|v| !v.is_empty());
    Ok(resolve(Path::new(
        &home.context("HOME is required for isolation")?,
    ))?)
}
/// Accepts `~/` in settings.
pub(crate) fn expand(path: &str) -> Result<PathBuf> {
    Ok(match path.strip_prefix("~/") {
        Some(rest) => home()?.join(rest),
        None if path == "~" => home()?,
        None => path.into(),
    })
}
pub(crate) fn quote(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}
/// A pattern that matches exactly this text.
fn literal(path: &Path) -> Result<String> {
    let text = path.to_str().context("paths have to be UTF-8")?;
    ensure!(!text.contains(['"', '\n']), "unsupported character in HOME");
    let mut out = String::new();
    for c in text.chars() {
        if !c.is_alphanumeric() && !matches!(c, '/' | '-' | '_' | ' ') {
            out.push('\\');
        }
        out.push(c);
    }
    Ok(out)
}
/// The folder that an agent works on: the repository around `dir`, or `dir` itself.
/// Never the home directory, which holds everything that an agent must not see.
pub fn project(dir: &Path) -> Result<PathBuf> {
    let dir = resolve(&dir.canonicalize()?)?;
    let home = home()?;
    ensure!(
        !home.starts_with(&dir),
        "{} contains your whole home directory. Start the agent in a project folder, or use --no-sandbox",
        dir.display()
    );
    Ok(dir
        .ancestors()
        .take_while(|d| !home.starts_with(d))
        .find(|d| d.join(".git").exists() || d.join(".jj").is_dir())
        .unwrap_or(&dir)
        .into())
}
/// Git data outside the project, for linked worktrees and submodules. The project
/// could name any folder there, so the other side has to agree.
fn repository(project: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(project.join(".git")).ok()?;
    let private = project
        .join(text.strip_prefix("gitdir:")?.trim())
        .canonicalize()
        .ok()?;
    if let Ok(back) = fs::read_to_string(private.join("gitdir")) {
        let back = Path::new(back.trim()).canonicalize().ok()?;
        let common = fs::read_to_string(private.join("commondir")).ok()?;
        let common = private.join(common.trim()).canonicalize().ok()?;
        return (back == project.join(".git").canonicalize().ok()?
            && private.parent()? == common.join("worktrees"))
        .then_some(common);
    }
    let modules = private.ancestors().find(|d| d.ends_with(".git/modules"))?;
    project
        .starts_with(modules.parent()?.parent()?)
        .then_some(private)
}
/// Files that belong to a program: every link on the way to it, and what is
/// installed next to it.
pub(crate) fn program(cmd: &Command) -> Result<Vec<PathBuf>> {
    let name = Path::new(cmd.get_program());
    let mut path = if name.components().count() > 1 {
        std::path::absolute(name)?
    } else {
        env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(name))
            .find(|p| p.is_file())
            .with_context(|| format!("`{}` is not installed, or not on PATH", name.display()))?
    };
    ensure!(path.is_file(), "`{}` does not exist", path.display());
    let home = home()?;
    let mut found = vec![];
    for _ in 0..16 {
        let parent = resolve(path.parent().context("invalid program")?)?;
        let real = parent.join(path.file_name().context("invalid program")?);
        // Packages of Node.js start with a script that needs the rest of the
        // installation.
        let modules = real
            .ancestors()
            .filter(|d| d.ends_with("node_modules"))
            .last();
        let tree = modules
            .map(|m| {
                m.parent()
                    .filter(|lib| lib.ends_with("lib"))
                    .and_then(Path::parent)
                    .unwrap_or(m)
            })
            .unwrap_or(&parent);
        found.push(if home.starts_with(tree) {
            real.clone()
        } else {
            tree.into()
        });
        match fs::read_link(&real) {
            Ok(next) => path = parent.join(next),
            Err(_) => return Ok(found),
        }
    }
    anyhow::bail!("too many links to `{}`", name.display())
}

pub(crate) fn folder(variable: &str, default: PathBuf) -> PathBuf {
    env::var_os(variable)
        .filter(|v| !v.is_empty())
        .map_or(default, PathBuf::from)
}
/// Codex keeps its login in the Keychain only if it is told to.
fn codex_keyring(home: &Path) -> bool {
    fs::read_to_string(home.join("config.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .is_some_and(|t| {
            matches!(
                t.get("cli_auth_credentials_store").and_then(|v| v.as_str()),
                Some("keyring" | "auto")
            )
        })
}
/// The known harness whose folders apply.
fn kind(cfg: &Config, harness: &Harness) -> Option<HarnessKind> {
    harness.kind.or_else(|| {
        let base = cfg.harnesses.get(&harness.name)?.sandbox.as_deref()?;
        HarnessKind::parse(base).ok()
    })
}
/// How far an agent gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Native(NetworkMode),
    /// Only listed hosts, through a proxy.
    Listed,
}
impl std::str::FromStr for Reach {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            hub_schema::egress::MODE => Self::Listed,
            _ => Self::Native(s.parse()?),
        })
    }
}
impl std::fmt::Display for Reach {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Native(mode) => mode.fmt(f),
            Self::Listed => f.write_str(hub_schema::egress::MODE),
        }
    }
}
/// Sources of code and packages. All but the first two only hand out what is public.
const COMMON: &[&str] = &[
    "github.com",
    "api.github.com",
    "codeload.github.com",
    "raw.githubusercontent.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "crates.io",
    "index.crates.io",
    "static.crates.io",
    "registry.npmjs.org",
    "pypi.org",
    "files.pythonhosted.org",
];
/// Local ports that an agent does not start without. Both choose a free one each time,
/// so the rules cannot name it. OpenCode also connects to its own server there.
pub(crate) fn local_rules(cfg: &Config, harness: &Harness) -> &'static str {
    match kind(cfg, harness) {
        Some(HarnessKind::GeminiCli) => {
            "(allow network-bind (local ip \"localhost:*\"))\n\
             (allow network-inbound (local ip \"localhost:*\"))\n"
        }
        Some(HarnessKind::OpenCode) => {
            "(allow network-bind (local ip \"localhost:*\"))\n\
             (allow network-inbound (local ip \"localhost:*\"))\n\
             (allow network-outbound (remote ip \"localhost:*\"))\n"
        }
        _ => "",
    }
}
/// The hosts that an agent with the network `allowlist` may reach.
pub fn hosts(cfg: &Config, harness: &Harness, account: &Account) -> Vec<String> {
    let own: &[&str] = match kind(cfg, harness) {
        Some(HarnessKind::ClaudeCode) => &[
            "api.anthropic.com",
            "platform.claude.com",
            "mcp-proxy.anthropic.com",
        ],
        Some(HarnessKind::Codex) => &[
            "chatgpt.com",
            "ab.chatgpt.com",
            "api.openai.com",
            "auth.openai.com",
        ],
        Some(HarnessKind::OpenCode) => &["opencode.ai", "models.opencode.ai", "models.dev"],
        Some(HarnessKind::GeminiCli) => &[
            "aicode.googleapis.com",
            "cloudcode-pa.googleapis.com",
            "daily-cloudcode-pa.googleapis.com",
            "generativelanguage.googleapis.com",
            "oauth2.googleapis.com",
            "www.googleapis.com",
        ],
        None => &[],
    };
    let mut all: Vec<String> = own.iter().chain(COMMON).map(|h| h.to_string()).collect();
    all.extend(account.base_url.as_deref().and_then(crate::egress::host_of));
    hub_schema::egress::combine(all, &cfg.allow_hosts)
}
pub fn network(cfg: &Config, harness: &Harness) -> Result<Reach> {
    let own = cfg
        .presets
        .get(&harness.name)
        .and_then(|p| p.network.as_ref());
    match cfg.harness_network.as_ref().or(own) {
        Some(mode) => Ok(mode.parse()?),
        // Every agent has to reach its model.
        None => Ok(Reach::Native(NetworkMode::Allow)),
    }
}
/// How far the agent may use the login keychain: not at all, read or write.
pub fn keychain<'a>(cfg: &'a Config, launch: &Launch) -> &'a str {
    if launch.account.mode == AuthMode::Api {
        return "none";
    }
    let needed = match kind(cfg, launch.harness) {
        Some(HarnessKind::ClaudeCode) => true,
        Some(HarnessKind::Codex) => {
            home().is_ok_and(|home| codex_keyring(&folder("CODEX_HOME", home.join(".codex"))))
        }
        _ => false,
    };
    let own = cfg
        .presets
        .get(&launch.harness.name)
        .and_then(|p| p.keychain.as_deref());
    own.unwrap_or(if needed { "read" } else { "none" })
}

/// What an agent in `dir` could reach, for people. Nothing starts and no key is read.
pub fn describe(
    cfg: &Config,
    harness: &Harness,
    account: &Account,
    dir: &Path,
) -> Result<serde_json::Value> {
    let launch = Launch {
        harness,
        account,
        relay: None,
    };
    let reach = network(cfg, harness)?;
    let inside = resolve(&dir.canonicalize()?)?;
    let a = access(cfg, &launch, &resolve(&project(dir)?)?, &inside)?;
    let mut deny: Vec<_> = [".ssh", ".aws", ".gnupg", "Library/Keychains"]
        .iter()
        .map(|name| home().map(|h| h.join(name)))
        .collect::<Result<_>>()?;
    deny.push(resolve(&std::path::absolute(&cfg.home)?)?);
    deny.extend(a.deny);
    // memcage opens the shared folder for temporary files to every agent.
    let mut write = a.write;
    write.push("/private/tmp".into());
    let list = |mut all: Vec<PathBuf>| {
        all.retain(|p| p.exists());
        all.sort();
        all.dedup();
        all
    };
    Ok(serde_json::json!({
        "agent": harness.name,
        "write": list(write),
        "read": list(a.read),
        "deny": list(deny),
        "network": reach.to_string(),
        "local_servers": match reach {
            Reach::Native(NetworkMode::Allow | NetworkMode::Localhost) => true,
            Reach::Native(_) => false,
            Reach::Listed => local_rules(cfg, harness).contains("outbound"),
        },
        "hosts": (reach == Reach::Listed).then(|| hosts(cfg, harness, account)),
        "keychain": keychain(cfg, &launch),
    }))
}

/// `inside` is the folder of the project that the agent starts in.
pub(crate) fn access(
    cfg: &Config,
    launch: &Launch,
    project: &Path,
    inside: &Path,
) -> Result<Access> {
    let home = home()?;
    let mut a = Access::default();
    let at = |name: &str| home.join(name);
    // Identity and aliases of Git. Without them it refuses to work at all.
    a.read.extend([at(".gitconfig"), at(".config/git")]);
    a.read.push(at(".local/bin"));
    let xdg = |variable, default: &str| folder(variable, at(default)).join("opencode");
    let mut own = vec![];
    match kind(cfg, launch.harness) {
        Some(HarnessKind::ClaudeCode) => {
            own.push(folder("CLAUDE_CONFIG_DIR", at(".claude")));
            a.read.push(at(".local/share/claude"));
            a.write.push(at(".local/state/claude"));
            a.write.push(at(".cache/claude"));
            // The file is replaced through a lock and a temporary file next to it.
            let file = literal(&at(".claude.json"))?;
            a.rules.push_str(&format!(
                "(allow file-read* file-write* (regex #\"^{file}(\\.[^/]*)?$\"))\n"
            ));
        }
        Some(HarnessKind::Codex) => own.push(folder("CODEX_HOME", at(".codex"))),
        Some(HarnessKind::GeminiCli) => {
            own.push(folder("GEMINI_CLI_HOME", home.clone()).join(".gemini"))
        }
        Some(HarnessKind::OpenCode) => {
            let (state, config) = (
                xdg("XDG_STATE_HOME", ".local/state"),
                xdg("XDG_CONFIG_HOME", ".config"),
            );
            // Access to the background service would be a way out of the sandbox.
            a.deny
                .extend([state.join("service.json"), config.join("service.json")]);
            own.extend([
                xdg("XDG_DATA_HOME", ".local/share"),
                xdg("XDG_CACHE_HOME", ".cache"),
                state,
                config,
            ]);
            a.read.push(at(".opencode"));
        }
        None => {}
    }
    // Settings are often links into a folder with dotfiles.
    for dir in &own {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|t| t.is_symlink())
                && let Ok(target) = entry.path().canonicalize()
                && !home.starts_with(&target)
            {
                a.read.push(target);
            }
        }
    }
    a.write.extend(own);

    if cfg.read_only {
        a.read.push(project.into());
    } else {
        a.write.push(project.into());
        a.write.extend(repository(project));
    }
    for dir in &cfg.add_dirs {
        let dir = resolve(
            &dir.canonicalize()
                .with_context(|| format!("--add-dir {}: no such folder", dir.display()))?,
        )?;
        ensure!(
            !home.starts_with(&dir),
            "--add-dir {} contains your whole home directory",
            dir.display()
        );
        a.write.push(dir);
    }
    let text = |paths: &[PathBuf]| -> Result<Vec<PathBuf>> {
        paths
            .iter()
            .map(|p| expand(p.to_str().context("paths have to be UTF-8")?))
            .collect()
    };
    a.read.extend(text(&cfg.harness_read)?);
    a.write.extend(text(&cfg.harness_write)?);
    if let Some(own) = cfg.presets.get(&launch.harness.name) {
        let list = |paths: &[String]| paths.iter().map(|p| expand(p)).collect::<Result<Vec<_>>>();
        a.read.extend(list(&own.read)?);
        a.write.extend(list(&own.write)?);
        a.deny.extend(list(&own.deny)?);
    }
    for list in [&mut a.read, &mut a.write, &mut a.deny] {
        for path in list.iter_mut() {
            *path = resolve(path)?;
        }
    }
    let skills = crate::skills::grants(cfg, kind(cfg, launch.harness), &home, project, inside)?;
    let named = cfg.add_dirs.iter().map(|d| d.canonicalize());
    let named: Vec<_> = named.collect::<std::io::Result<_>>()?;
    let project_too = (!cfg.read_only).then(|| project.to_owned());
    for dir in project_too.iter().chain(&named) {
        ensure!(
            !skills
                .locked
                .iter()
                .any(|s| redirect_private(dir).starts_with(s)),
            "{} is a folder of skills, which agents cannot change. Use --no-sandbox to work on skills",
            dir.display()
        );
    }
    // An exception of the user from what the preset allows wins here too.
    let shared = skills.read.iter();
    let shared = shared.filter(|p| !a.deny.iter().any(|d| p.starts_with(d)));
    a.read.extend(shared.cloned().collect::<Vec<_>>());
    a.rules.push_str(&skills.rules(&home));
    a.missing = skills.missing;
    a.skills = skills.locked;
    let around = a.skills.iter().filter_map(|p| p.parent());
    let around = around.filter(|d| !d.exists() && !a.missing.iter().any(|m| m == d));
    let around: Vec<_> = around.map(Path::to_owned).collect();
    a.skills.extend(around);

    // Settings of administrators. Codex does not start without looking for them.
    let domain = match kind(cfg, launch.harness) {
        Some(HarnessKind::ClaudeCode) => " \"com.anthropic.claudecode\"",
        Some(HarnessKind::Codex) => " \"com.openai.codex\"",
        _ => "",
    };
    a.rules.push_str(&format!(
        "(allow user-preference-read (preference-domain \"kCFPreferencesAnyApplication\"{domain}))\n\
         (allow ipc-posix-shm-read-data (ipc-posix-name-prefix \"apple.cfprefs.\"))\n"
    ));
    // Programs outside the sandbox listen on sockets, some of which run commands.
    let base = quote(home.to_str().context("HOME has to be UTF-8")?);
    a.rules.push_str(&format!(
        "(deny network-outbound (remote unix-socket (subpath \"{base}\")))\n\
         (deny network-outbound (remote unix-socket (path-literal \"/private/var/run/docker.sock\")))\n\
         (deny network-outbound (remote unix-socket (path-regex #\"^/private/tmp/com\\.apple\\.launchd\")))\n\
         (deny file-read* file-write* (regex #\"^/private/tmp/ah-\"))\n\
         (deny network-outbound (remote unix-socket (path-regex #\"^/private/tmp/ah-\")))\n"
    ));
    if let Some((_, socket)) = launch.relay.and_then(|r| r.split_once('@')) {
        let socket = redirect_private(Path::new(socket));
        let socket = quote(socket.to_str().context("invalid relay")?);
        a.rules.push_str(&format!(
            "(allow file-read* file-write-data (literal \"{socket}\"))\n\
             (allow network-outbound (remote unix-socket (path-literal \"{socket}\")))\n"
        ));
    }
    let keychain = keychain(cfg, launch);
    if keychain != "none" || kind(cfg, launch.harness) == Some(HarnessKind::Codex) {
        // Codex checks certificates with this service. Without access to the file of
        // the login keychain, nothing in it can be read.
        a.rules
            .push_str("(allow mach-lookup (global-name \"com.apple.SecurityServer\"))\n");
    }
    if keychain != "none" {
        let dir = quote(home.join("Library/Keychains").to_str().unwrap_or_default());
        a.rules
            .push_str("(allow mach-lookup (global-name \"com.apple.securityd.xpc\"))\n");
        a.rules.push_str(&if keychain == "write" {
            // The library replaces the file, which needs the folder.
            format!("(allow file-read* file-write* (subpath \"{dir}\"))\n")
        } else {
            format!(
                "(allow file-read-metadata (literal \"{dir}\"))\n\
                 (allow file-read* (literal \"{dir}/login.keychain-db\"))\n"
            )
        });
    }
    Ok(a)
}

/// The environment of an agent: that of the user without accounts that were not
/// chosen, plus the one that was.
pub(crate) fn environment(cmd: &mut Command, cfg: &Config, launch: &Launch) {
    for name in BILLING.iter().chain(SESSION) {
        cmd.env_remove(name);
    }
    for (name, _) in env::vars_os() {
        if name
            .to_str()
            .is_some_and(|n| SESSION_PREFIXES.iter().any(|p| n.starts_with(p)))
        {
            cmd.env_remove(name);
        }
    }
    for name in cfg
        .auth
        .profiles
        .values()
        .flat_map(|p| p.key_env.iter().chain(&p.inject_as))
    {
        cmd.env_remove(name);
    }
    cmd.env_remove("AGENTHUB_CONTROL")
        .env_remove("AGENTHUB_RELAY")
        .env("AGENTHUB_DELEGATE_DEPTH", cfg.depth.to_string());
    if let Some(relay) = launch.relay {
        cmd.env("AGENTHUB_RELAY", relay);
    }
    let account = launch.account;
    let mut labels = format!("agenthub.auth_mode={}", account.mode.name());
    if let Some(profile) = &account.profile
        && profile
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        labels.push_str(&format!(",agenthub.profile={profile}"));
    }
    if let Some(old) = env::var("OTEL_RESOURCE_ATTRIBUTES")
        .ok()
        .filter(|v| !v.is_empty())
    {
        labels = format!("{old},{labels}");
    }
    cmd.env("OTEL_RESOURCE_ATTRIBUTES", labels);
    let Some((variable, key)) = &account.key else {
        return;
    };
    cmd.env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .env(variable, key.expose());
    let mut set = |name: &str, value: &Option<String>| {
        if let Some(value) = value {
            cmd.env(name, value);
        }
    };
    match launch.harness.kind {
        Some(HarnessKind::ClaudeCode) => {
            set("ANTHROPIC_BASE_URL", &account.base_url);
            set("ANTHROPIC_MODEL", &account.model);
            // Commands of the agent do not need the key.
            cmd.env("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1");
        }
        Some(HarnessKind::GeminiCli) => {
            set("GOOGLE_GEMINI_BASE_URL", &account.base_url);
            set("GEMINI_MODEL", &account.model);
        }
        // Both read these settings from arguments or a configuration.
        Some(HarnessKind::Codex | HarnessKind::OpenCode) => {}
        None => {
            set("AGENTHUB_BASE_URL", &account.base_url);
            set("AGENTHUB_MODEL", &account.model);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn worktrees_only_reach_repositories_that_know_them() -> Result<()> {
        let t = tempfile::tempdir()?;
        let top = t.path().canonicalize()?;
        let git = |args: &[&str]| {
            let id = ["-c", "user.name=t", "-c", "user.email=t@example.org"];
            let mut git = Command::new("git");
            let ok = git
                .args(id)
                .args(args)
                .current_dir(&top)
                .status()?
                .success();
            ensure!(ok, "git failed");
            anyhow::Ok(())
        };
        git(&["init", "-q", "main"])?;
        git(&["-C", "main", "commit", "-q", "--allow-empty", "-m", "one"])?;
        git(&["-C", "main", "worktree", "add", "-q", "../side"])?;
        let common = top.join("main/.git");
        assert_eq!(repository(&top.join("side")), Some(common.clone()));
        assert_eq!(repository(&top.join("main")), None);
        // A project that points at a repository of somebody else gets nothing.
        fs::create_dir(top.join("evil"))?;
        let link = common.join("worktrees/side");
        fs::write(top.join("evil/.git"), format!("gitdir: {}", link.display()))?;
        assert_eq!(repository(&top.join("evil")), None);
        fs::write(top.join("evil/.git"), "gitdir: /etc")?;
        assert_eq!(repository(&top.join("evil")), None);
        Ok(())
    }
    #[test]
    fn patterns_match_only_their_text() -> Result<()> {
        assert_eq!(literal(Path::new("/U/a.b+c"))?, "/U/a\\.b\\+c");
        assert!(literal(Path::new("/U/\"x")).is_err());
        Ok(())
    }
}
