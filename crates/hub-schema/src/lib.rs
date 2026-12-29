//! Shared data contracts and private configuration storage.

use serde::{Deserialize, Serialize};
pub mod auth;
pub mod egress;
pub use auth::{Account, AuthMode, Choice, Harness};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HarnessKind {
    ClaudeCode,
    Codex,
    GeminiCli,
    OpenCode,
}

/// Normalized OpenTelemetry GenAI span, with an optional archived payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetrySpan {
    pub trace_id: String,
    pub parent_span_id: Option<String>,
    pub harness: HarnessKind,
    pub model: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub latency_ms: u64,
    pub blob_hash: Option<String>,
}

/// A session's link to a line range at a particular revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTraceEdge {
    pub repo_id: String,
    pub file_path: String,
    pub line_start: u32,
    pub line_end: u32,
    pub vcs_rev: String,
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffCapsule {
    pub goal: String,
    pub vcs_diff: String,
    pub last_test_error: Option<String>,
    pub dead_ends: Vec<String>,
    pub blob_refs: Vec<String>,
    /// The whole handoff as text, ready to read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packet: Option<String>,
}

pub type HubError = anyhow::Error;
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};

impl HarnessKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude",
            Self::Codex => "codex",
            Self::GeminiCli => "gemini",
            Self::OpenCode => "opencode",
        }
    }
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_lowercase().as_str() {
            "claude" | "claudecode" | "claude-code" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "gemini" | "geminicli" => Ok(Self::GeminiCli),
            "opencode" => Ok(Self::OpenCode),
            _ => anyhow::bail!("unknown harness"),
        }
    }
}
type Sink = Box<dyn Fn(&str) + Send + Sync>;
static NOTICES: std::sync::OnceLock<Sink> = std::sync::OnceLock::new();
/// Sends all later notices to `sink`, for a program that draws the whole terminal.
pub fn redirect_notices(sink: impl Fn(&str) + Send + Sync + 'static) {
    let _ = NOTICES.set(Box::new(sink));
}
/// Whether the error output is free for text of any kind.
pub fn plain_terminal() -> bool {
    NOTICES.get().is_none()
}
/// Tells the user something that does not stop the work.
pub fn notice(text: &str) {
    match NOTICES.get() {
        Some(sink) => sink(text),
        None => eprintln!("{text}"),
    }
}
pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
pub fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "expected private directory"
    );
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}
/// Replace a file in one step and wait until it is on disk.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    write(path, bytes, true)
}
/// Replace a file in one step. For caches, which can be written again.
pub fn cache_write(path: &Path, bytes: &[u8]) -> Result<()> {
    write(path, bytes, false)
}
/// Adds a line to a private file. A full one makes room by becoming `NAME.1`.
pub fn cache_append(path: &Path, line: &str, limit: u64) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    private_dir(path.parent().context("no parent")?)?;
    if fs::metadata(path).is_ok_and(|m| m.len() >= limit) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        fs::rename(path, old)?;
    }
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?
        .write_all(line.as_bytes())?;
    Ok(())
}
fn write(path: &Path, bytes: &[u8], sync: bool) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().context("no parent")?;
    let mut f = tempfile::NamedTempFile::new_in(dir)?;
    f.write_all(bytes)?;
    if sync {
        f.as_file().sync_all()?;
    }
    f.persist(path)?;
    if sync {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryOverride {
    pub backfill_days: Option<u32>,
    pub tail_only: Option<bool>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Logs {
    pub backfill_days: u32,
    pub tail_only: bool,
    pub overrides: BTreeMap<String, HistoryOverride>,
    #[serde(flatten)]
    pub paths: BTreeMap<String, Vec<PathBuf>>,
}
impl Default for Logs {
    fn default() -> Self {
        Self {
            backfill_days: 7,
            tail_only: false,
            overrides: BTreeMap::new(),
            paths: BTreeMap::new(),
        }
    }
}
impl std::ops::Deref for Logs {
    type Target = BTreeMap<String, Vec<PathBuf>>;
    fn deref(&self) -> &Self::Target {
        &self.paths
    }
}
impl std::ops::DerefMut for Logs {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.paths
    }
}
impl Logs {
    pub fn history(&self, h: HarnessKind) -> (u32, bool) {
        let setting = self.overrides.get(h.name());
        (
            setting
                .and_then(|s| s.backfill_days)
                .unwrap_or(self.backfill_days),
            setting.and_then(|s| s.tail_only).unwrap_or(self.tail_only),
        )
    }
}

/// Folders of Agent Skills. Agents read them and never change them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Skills {
    /// Whether agents see the skills that they share and those behind links.
    pub enabled: bool,
    /// More folders with skills, for all agents.
    pub read: Vec<String>,
}
impl Default for Skills {
    fn default() -> Self {
        Self {
            enabled: true,
            read: vec![],
        }
    }
}

/// Handoffs between agents, and the summaries that models write for them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Handoff {
    /// Most tokens of a packet.
    pub tokens: usize,
    /// Longest wait for Git, in milliseconds.
    pub git_ms: u64,
    /// Projects, by folder, whose handoffs are also added to a CHRONICLE.md.
    pub chronicle: Vec<String>,
    /// Let a small model summarize the session at `steps`.
    pub checkpoints: bool,
    /// Percent of the five-hour limit at which that happens.
    pub steps: Vec<u8>,
    /// Percent of the context window at which it happens too.
    pub context_step: u8,
    /// Nothing is summarized again before there are this many turns or changed files.
    pub min_turns: u32,
    pub min_files: u32,
    /// Tokens that a model gets to read, and the most it may ever get.
    pub digest_tokens: usize,
    pub digest_max_tokens: usize,
    pub timeout_secs: u64,
    pub memory_mb: u64,
    /// Who summarizes the sessions of a harness, if not its own small model.
    pub summarizer: BTreeMap<String, Summarizer>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Summarizer {
    pub model: Option<String>,
    /// A program that reads the prompt from standard input and prints the summary.
    pub command: Option<Vec<String>>,
    /// API account from `[auth.profiles]`.
    pub profile: Option<String>,
    pub memory_mb: Option<u64>,
}
impl Default for Handoff {
    fn default() -> Self {
        Self {
            tokens: 1800,
            git_ms: 35,
            chronicle: vec![],
            checkpoints: false,
            steps: vec![20, 40, 60, 80, 90],
            context_step: 80,
            min_turns: 5,
            min_files: 3,
            digest_tokens: 20_000,
            digest_max_tokens: 25_000,
            timeout_secs: 25,
            memory_mb: 512,
            summarizer: BTreeMap::new(),
        }
    }
}
impl Handoff {
    fn check(&self) -> Result<()> {
        ensure!(
            (600..=8000).contains(&self.tokens),
            "handoff.tokens must be between 600 and 8000"
        );
        ensure!(
            self.digest_tokens <= self.digest_max_tokens
                && (2000..=50_000).contains(&self.digest_max_tokens),
            "handoff.digest_max_tokens must be between 2000 and 50000, and not below digest_tokens"
        );
        ensure!(
            self.steps.iter().all(|s| (1..=99).contains(s)),
            "handoff.steps must be between 1 and 99"
        );
        ensure!(
            (5..=300).contains(&self.timeout_secs) && (128..=4096).contains(&self.memory_mb),
            "handoff.timeout_secs or handoff.memory_mb is out of range"
        );
        Ok(())
    }
}

/// The terminal workspace that `ah` opens.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Workspace {
    /// Key that opens the menu, as `ctrl+` and a character.
    pub prefix: String,
    /// Clicks select a pane and the wheel scrolls it.
    pub mouse: bool,
    /// Lines that every pane keeps above the screen.
    pub scrollback: u32,
    /// Put a new agent next to the others while there is room.
    pub auto_split: bool,
}
impl Default for Workspace {
    fn default() -> Self {
        Self {
            prefix: r"ctrl+\".into(),
            mouse: true,
            scrollback: 500,
            auto_split: true,
        }
    }
}
impl Workspace {
    /// The control character of the prefix key.
    pub fn prefix_byte(&self) -> Result<u8> {
        let name = self.prefix.to_lowercase();
        let key = name.strip_prefix("ctrl+").and_then(|k| match k {
            "space" => Some(b'@'),
            _ => k.bytes().next().filter(|_| k.len() == 1),
        });
        key.filter(|k| matches!(k, b'a'..=b'z' | b'@' | b'\\' | b']' | b'^' | b'_'))
            .map(|k| k & 0x1f)
            // Tab, Enter and the line feed have to stay keys.
            .filter(|k| !matches!(k, 9 | 10 | 13))
            .with_context(|| {
                r"workspace.prefix has to be ctrl+ and a letter or one of \ ] ^ _ space, but not i, j or m"
            })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    #[serde(skip)]
    pub home: PathBuf,
    #[serde(skip)]
    pub traceparent: Option<String>,
    #[serde(skip)]
    pub control: Option<PathBuf>,
    #[serde(skip)]
    pub clone_workspace: bool,
    #[serde(skip)]
    pub sandbox: Option<String>,
    #[serde(skip)]
    pub mock_browser: bool,
    /// Run harnesses without Seatbelt.
    #[serde(skip)]
    pub unconfined: bool,
    /// Folders that this run may also change.
    #[serde(skip)]
    pub add_dirs: Vec<PathBuf>,
    /// Account that the command line asks for.
    #[serde(skip)]
    pub choice: Choice,
    /// Number of delegations between this process and the user.
    #[serde(skip)]
    pub depth: u32,
    /// Agents may look at the project and not change it.
    #[serde(skip)]
    pub read_only: bool,
    /// Nobody asked for this run, so it says nothing to the user.
    #[serde(skip)]
    pub quiet: bool,
    /// An agent works without a user who could answer its questions.
    #[serde(skip)]
    pub unattended: bool,
    /// Network access of the agent on whose behalf this process acts.
    #[serde(skip)]
    pub reach: Option<String>,
    /// The only hosts that this agent may reach, with `--net allowlist`.
    #[serde(skip)]
    pub hosts: Option<Vec<String>>,
    /// Account and profile of that agent.
    #[serde(skip)]
    pub account: Option<(AuthMode, Option<String>)>,
    pub harness_profile: String,
    pub harness_network: Option<String>,
    /// Hosts that agents with the network `allowlist` may reach in addition, and with
    /// `!` in front the usual ones that they may not.
    pub allow_hosts: Vec<String>,
    pub browser_network: String,
    pub sandbox_network: String,
    pub harness_read: Vec<PathBuf>,
    pub harness_write: Vec<PathBuf>,
    pub auth: auth::Auth,
    pub harnesses: BTreeMap<String, auth::CustomHarness>,
    pub presets: BTreeMap<String, auth::Preset>,
    pub skills: Skills,
    pub workspace: Workspace,
    pub handoff: Handoff,
    /// Agents that may run at the same time.
    pub max_agents: u32,
    /// How deep delegated agents may delegate again.
    pub max_delegate_depth: u32,
    pub logs: Logs,
    /// Port for telemetry on 127.0.0.1. Zero picks a free one.
    pub otlp_port: u16,
    pub prune: bool,
    pub retention_days: Option<u32>,
    pub machine_gb: u64,
    pub harness_mb: u64,
    pub harness_idle: u64,
    pub moli_mb: u64,
    pub moli_idle: u64,
    pub chrome_mb: u64,
    pub chrome_idle: u64,
    pub harness: String,
    pub acp: BTreeMap<String, Vec<String>>,
    pub native: BTreeMap<String, Vec<String>>,
    pub providers: Vec<String>,
    pub keychain: BTreeMap<String, String>,
    pub timeout_secs: u64,
    pub cache_secs: u64,
    pub browsers: BTreeMap<String, PathBuf>,
    pub allow_private: Vec<std::net::IpAddr>,
    pub sensitive_domains: Vec<String>,
    pub provider_urls: BTreeMap<String, String>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            home: PathBuf::new(),
            traceparent: None,
            control: None,
            clone_workspace: false,
            sandbox: None,
            mock_browser: false,
            unconfined: false,
            add_dirs: vec![],
            choice: Choice::default(),
            depth: 0,
            read_only: false,
            quiet: false,
            unattended: false,
            reach: None,
            hosts: None,
            account: None,
            harness_profile: "workspace".into(),
            harness_network: None,
            allow_hosts: vec![],
            browser_network: "localhost".into(),
            sandbox_network: "deny".into(),
            harness_read: vec![],
            harness_write: vec![],
            auth: auth::Auth::default(),
            harnesses: BTreeMap::new(),
            presets: BTreeMap::new(),
            skills: Skills::default(),
            workspace: Workspace::default(),
            handoff: Handoff::default(),
            max_agents: 3,
            max_delegate_depth: 1,
            logs: Logs::default(),
            otlp_port: 4318,
            prune: false,
            retention_days: None,
            machine_gb: 16,
            harness_mb: 3072,
            harness_idle: 600,
            moli_mb: 400,
            moli_idle: 90,
            chrome_mb: 1200,
            chrome_idle: 60,
            harness: "claude".into(),
            acp: BTreeMap::new(),
            native: BTreeMap::new(),
            providers: ["exa", "parallel", "brave", "linkup"]
                .map(String::from)
                .to_vec(),
            keychain: BTreeMap::new(),
            timeout_secs: 15,
            cache_secs: 3600,
            browsers: BTreeMap::new(),
            allow_private: vec![],
            sensitive_domains: vec![],
            provider_urls: BTreeMap::new(),
        }
    }
}
impl Config {
    /// Determine the state directory without touching the filesystem.
    pub fn location() -> Result<PathBuf> {
        if let Some(path) = std::env::var_os("AGENTHUB_HOME") {
            ensure!(!path.is_empty(), "empty AGENTHUB_HOME");
            return Ok(path.into());
        }
        Ok(
            PathBuf::from(std::env::var_os("HOME").context("missing HOME")?)
                .join(".local/share/agenthub"),
        )
    }
    pub fn load() -> Result<Self> {
        Self::open(Self::location()?)
    }
    pub fn open(home: PathBuf) -> Result<Self> {
        private_dir(&home)?;
        let p = home.join("config.toml");
        if !p.try_exists()? {
            atomic_write(&p, toml::to_string_pretty(&Self::default())?.as_bytes())?;
        }
        ensure!(p.symlink_metadata()?.is_file(), "invalid config path");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600))?;
        Self::inspect(home)
    }
    /// Parse settings and environment overrides without initializing or repairing state.
    pub fn inspect(home: PathBuf) -> Result<Self> {
        let p = home.join("config.toml");
        let input = match p.symlink_metadata() {
            Ok(m) if m.is_file() => fs::read_to_string(p)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            _ => anyhow::bail!("invalid config path"),
        };
        let mut t = input
            .parse::<toml::Table>()
            .map_err(|_| anyhow::anyhow!("invalid config TOML"))?;
        for (k, v) in std::env::vars_os() {
            if let Some(key) = k.to_str().and_then(|s| s.strip_prefix("AGENTHUB_CONFIG_")) {
                let s = v.to_string_lossy();
                let val = format!("v={s}")
                    .parse::<toml::Table>()
                    .ok()
                    .and_then(|mut t| t.remove("v"))
                    .unwrap_or_else(|| toml::Value::String(s.into_owned()));
                t.insert(key.to_lowercase(), val);
            }
        }
        let mut cfg: Self = t.try_into().map_err(|e: toml::de::Error| {
            // Only this kind of message has names and no values.
            match e.message().lines().next() {
                Some(text) if text.starts_with("unknown field") => {
                    anyhow::anyhow!("invalid config: {text}")
                }
                _ => anyhow::anyhow!("invalid config field or type"),
            }
        })?;
        cfg.home = home;
        ensure!(
            cfg.timeout_secs > 0
                && cfg.harness_idle > 0
                && cfg.chrome_idle > 0
                && cfg.moli_idle > 0,
            "timeouts must be positive"
        );
        ensure!(
            (1..=16).contains(&cfg.max_agents),
            "max_agents must be between 1 and 16"
        );
        ensure!(
            cfg.workspace.scrollback <= 100_000,
            "workspace.scrollback must be at most 100000 lines"
        );
        cfg.workspace.prefix_byte()?;
        cfg.handoff.check()?;
        egress::check(&cfg.allow_hosts)?;
        cfg.check_accounts()?;
        Ok(cfg)
    }
    pub fn key(&self, provider: &str) -> Option<String> {
        std::env::var(format!("{}_API_KEY", provider.to_uppercase()))
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| {
                self.keychain
                    .get(provider)
                    .and_then(|service| keychain(service))
            })
    }
}
#[cfg(target_os = "macos")]
pub(crate) fn keychain(service: &str) -> Option<String> {
    let output = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-w"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}
#[cfg(not(target_os = "macos"))]
pub(crate) fn keychain(_: &str) -> Option<String> {
    None
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_keys() {
        let of = |prefix: &str| {
            Workspace {
                prefix: prefix.into(),
                ..Default::default()
            }
            .prefix_byte()
            .ok()
        };
        assert_eq!(Workspace::default().prefix_byte().unwrap(), 0x1c);
        for (name, byte) in [
            ("ctrl+a", 1),
            ("Ctrl+B", 2),
            ("ctrl+space", 0),
            ("ctrl+]", 29),
        ] {
            assert_eq!(of(name), Some(byte), "{name}");
        }
        for name in [
            "", "a", "ctrl+", "ctrl+ab", "ctrl+m", "ctrl+i", "alt+a", "ctrl+[",
        ] {
            assert_eq!(of(name), None, "{name}");
        }
    }
    #[test]
    fn root_span_round_trips_without_parent_or_blob() {
        let span = TelemetrySpan {
            trace_id: "t1".into(),
            parent_span_id: None,
            harness: HarnessKind::Codex,
            model: "fixture".into(),
            tokens_in: 123,
            tokens_out: 45,
            latency_ms: 67,
            blob_hash: None,
        };
        let json = serde_json::to_string(&span).unwrap();
        assert_eq!(serde_json::from_str::<TelemetrySpan>(&json).unwrap(), span);
    }
}
