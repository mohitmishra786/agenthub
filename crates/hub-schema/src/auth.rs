//! Which account an agent uses. A subscription belongs to the vendor's own program,
//! which signs in and refreshes its login itself. The hub never reads that login. An
//! API key comes from the environment or the Keychain when an agent starts, and is
//! never written anywhere.
use crate::{Config, HarnessKind};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt};

/// Variables that make a harness bill an API account or talk to another server. They
/// are removed from every agent, and set again only for the account in use.
pub const BILLING: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_IDENTITY_TOKEN",
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_UNIX_SOCKET",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_USE_VERTEX",
    "OPENAI_API_KEY",
    "OPENAI_API_BASE",
    "OPENAI_BASE_URL",
    "CODEX_API_KEY",
    "OPENCODE_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_GEMINI_BASE_URL",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_VERTEX_BASE_URL",
];

/// The successor of Gemini CLI. It shares the folder, the login and the preset of
/// that harness, and its program is `agy`.
pub const ANTIGRAVITY: &str = "antigravity";
fn builtin(name: &str) -> bool {
    HarnessKind::parse(name).is_ok() || name == ANTIGRAVITY
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AuthMode {
    #[default]
    Subscription,
    Api,
}
impl AuthMode {
    /// The name in telemetry.
    pub fn name(self) -> &'static str {
        match self {
            Self::Subscription => "subscription",
            Self::Api => "api_key",
        }
    }
    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "subscription" => Ok(Self::Subscription),
            "api" | "api_key" => Ok(Self::Api),
            _ => anyhow::bail!("unknown auth mode, use subscription or api"),
        }
    }
}

/// A key that cannot be printed by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);
impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Auth {
    /// Harness name to `subscription` or the name of a profile.
    pub default: BTreeMap<String, String>,
    pub profiles: BTreeMap<String, Profile>,
}
/// An API account. Holds only the name of the place that has the key.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    /// The only harness that may use it. Any, if absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Name of the environment variable that has the key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    /// Service name of a generic password in the Keychain that is the key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keychain: Option<String>,
    /// Name of the variable that the agent reads the key from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_as: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_budget_usd: Option<f64>,
}
/// An agent that is not one of the four known ones.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CustomHarness {
    pub command: Vec<String>,
    /// `subscription` or the name of a profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
    /// Sandbox preset to start from: `custom` or the name of a known harness.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
}
/// Changes to the sandbox preset of one harness.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Preset {
    pub read: Vec<String>,
    pub write: Vec<String>,
    /// Exceptions from what the preset allows.
    pub deny: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// Access to the login keychain with a subscription: `none`, `read` or `write`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keychain: Option<String>,
}

/// A harness by the name that starts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Harness {
    pub name: String,
    pub kind: Option<HarnessKind>,
}
impl From<HarnessKind> for Harness {
    fn from(kind: HarnessKind) -> Self {
        Self {
            name: kind.name().into(),
            kind: Some(kind),
        }
    }
}
impl Harness {
    pub fn resolve(cfg: &Config, name: &str) -> Result<Self> {
        if let Ok(kind) = HarnessKind::parse(name) {
            return Ok(kind.into());
        }
        if name == ANTIGRAVITY {
            return Ok(Self {
                name: name.into(),
                kind: Some(HarnessKind::GeminiCli),
            });
        }
        ensure!(
            cfg.harnesses.contains_key(name),
            "unknown harness `{}`. Use claude, codex, opencode, gemini, antigravity or a name from [harnesses] in config.toml",
            name.chars().take(40).collect::<String>()
        );
        Ok(Self {
            name: name.into(),
            kind: None,
        })
    }
}

/// What the command line asks for.
#[derive(Debug, Clone, Default)]
pub struct Choice {
    pub mode: Option<AuthMode>,
    pub profile: Option<String>,
    pub max_budget_usd: Option<f64>,
}
/// The account of one agent.
#[derive(Debug, Clone, Default)]
pub struct Account {
    pub mode: AuthMode,
    pub profile: Option<String>,
    /// Variable that the agent reads the key from, and the key.
    pub key: Option<(String, Secret)>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub max_budget_usd: Option<f64>,
}
/// Where a harness looks for a key.
pub fn key_variable(kind: Option<HarnessKind>) -> Option<&'static str> {
    Some(match kind? {
        HarnessKind::ClaudeCode => "ANTHROPIC_API_KEY",
        HarnessKind::Codex => "OPENAI_API_KEY",
        HarnessKind::GeminiCli => "GEMINI_API_KEY",
        HarnessKind::OpenCode => "OPENCODE_API_KEY",
    })
}
fn variable_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}
impl Config {
    /// Errors name the setting and never its value, which could be a misplaced key.
    pub(crate) fn check_accounts(&self) -> Result<()> {
        for (name, p) in &self.auth.profiles {
            let at = |what: &str| format!("auth.profiles.{name}: {what}");
            // `--profile` also selects one of these sandbox profiles.
            ensure!(
                !matches!(name.as_str(), "workspace" | "build" | "subscription"),
                at("this name is reserved")
            );
            ensure!(
                p.key_env.is_none() || p.keychain.is_none(),
                at("set either key_env or keychain")
            );
            ensure!(
                p.key_env
                    .iter()
                    .chain(&p.inject_as)
                    .all(|v| variable_name(v)),
                at(
                    "key_env and inject_as are names of environment variables, such as WORK_API_KEY, never the key itself"
                )
            );
            ensure!(
                p.keychain.as_ref().is_none_or(|v| !v.trim().is_empty()
                    && !v.starts_with(['-'])
                    && !looks_like_key(v)),
                at("keychain is the service name of a Keychain item, never the key itself")
            );
            ensure!(
                p.base_url.as_deref().is_none_or(endpoint),
                at("base_url has to be https, or http on this machine, without credentials")
            );
            ensure!(
                p.max_budget_usd.is_none_or(|v| v.is_finite() && v > 0.0),
                at("max_budget_usd has to be positive")
            );
        }
        let known = |name: &str| builtin(name) || self.harnesses.contains_key(name);
        let account = |name: &str| name == "subscription" || self.auth.profiles.contains_key(name);
        for (harness, name) in &self.auth.default {
            ensure!(
                known(harness) && account(name),
                "auth.default.{harness}: unknown harness or profile"
            );
        }
        for (name, h) in &self.harnesses {
            let at = |what: &str| format!("harnesses.{name}: {what}");
            ensure!(
                !builtin(name)
                    && name.starts_with(|c: char| c.is_ascii_lowercase())
                    && name
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                at("use a new name of lowercase letters, digits and dashes")
            );
            ensure!(!h.command.is_empty(), at("command is missing"));
            ensure!(
                h.auth.as_deref().is_none_or(account),
                at("unknown auth profile")
            );
            ensure!(
                h.sandbox
                    .as_deref()
                    .is_none_or(|s| s == "custom" || HarnessKind::parse(s).is_ok()),
                at("sandbox is custom, claude, codex, opencode or gemini")
            );
        }
        for (name, p) in &self.presets {
            ensure!(known(name), "presets.{name}: unknown harness");
            ensure!(
                p.keychain
                    .as_deref()
                    .is_none_or(|v| matches!(v, "none" | "read" | "write")),
                "presets.{name}: keychain is none, read or write"
            );
        }
        Ok(())
    }
    /// Picks the account for an agent and fetches its key, if it uses one.
    pub fn account(&self, harness: &Harness, choice: &Choice) -> Result<Account> {
        let configured = || {
            let custom = self.harnesses.get(&harness.name);
            self.auth
                .default
                .get(&harness.name)
                .or(custom.and_then(|h| h.auth.as_ref()))
                .filter(|name| *name != "subscription")
                .cloned()
        };
        let name = match (choice.mode, &choice.profile) {
            (Some(AuthMode::Subscription), Some(_)) => {
                anyhow::bail!("a profile is an API account and excludes --auth subscription")
            }
            (Some(AuthMode::Subscription), None) => None,
            (_, Some(name)) => Some(name.clone()),
            (_, None) => configured(),
        };
        if name.is_none() && choice.mode != Some(AuthMode::Api) {
            return Ok(Account {
                max_budget_usd: choice.max_budget_usd,
                ..Default::default()
            });
        }
        let implicit = Profile::default();
        let profile = match &name {
            Some(name) => self.auth.profiles.get(name).with_context(|| {
                format!("no profile `{name}` in [auth.profiles] of config.toml")
            })?,
            None => &implicit,
        };
        let label = name.as_deref().unwrap_or("api");
        ensure!(
            profile
                .harness
                .as_deref()
                .is_none_or(|only| only == harness.name),
            "profile `{label}` is not for {}",
            harness.name
        );
        let usual = key_variable(harness.kind);
        let source = profile.key_env.as_deref().or(usual);
        let target = profile
            .inject_as
            .as_deref()
            .or(usual)
            .or(profile.key_env.as_deref())
            .with_context(|| {
                format!(
                    "profile `{label}` needs inject_as, the variable that {} reads its key from",
                    harness.name
                )
            })?;
        let key = match (&profile.keychain, source) {
            (Some(service), _) => crate::keychain(service)
                .filter(|v| !v.is_empty())
                .with_context(|| {
                    format!("profile `{label}`: no readable Keychain item with that service name")
                })?,
            (None, Some(var)) => std::env::var(var)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .with_context(|| format!("profile `{label}`: {var} is not set"))?,
            (None, None) => anyhow::bail!(
                "{} has no API account. Add a profile with key_env or keychain to config.toml",
                harness.name
            ),
        };
        Ok(Account {
            mode: AuthMode::Api,
            profile: name,
            key: Some((target.into(), Secret(key.trim().into()))),
            base_url: profile.base_url.clone(),
            model: profile.model.clone(),
            max_budget_usd: choice.max_budget_usd.or(profile.max_budget_usd),
        })
    }
}
fn looks_like_key(text: &str) -> bool {
    ["sk-", "AIza", "ghp_", "eyJ"]
        .iter()
        .any(|prefix| text.starts_with(prefix))
}
/// Encrypted, or not leaving this machine.
fn endpoint(url: &str) -> bool {
    let (local, rest) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
        (Some(rest), _) => (false, rest),
        (_, Some(rest)) => (true, rest),
        _ => return false,
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let name = host
        .strip_prefix("[::1]")
        .map_or_else(|| host.split(':').next().unwrap_or_default(), |_| "::1");
    !host.is_empty()
        && !host.contains('@')
        && !url.contains(|c: char| c.is_whitespace() || c.is_control())
        && (!local || matches!(name, "localhost" | "127.0.0.1" | "::1"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config(text: &str) -> Result<Config> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("config.toml"), text)?;
        Config::inspect(dir.path().into())
    }
    #[test]
    fn keys_are_refused_in_the_configuration() {
        for body in [
            "api_key = \"sk-ant-hidden\"",
            "key = \"hidden\"",
            "key_env = \"sk-ant-hidden\"",
            "keychain = \"sk-ant-hidden\"",
            "key_env = \"A\"\nkeychain = \"hidden\"",
            "base_url = \"https://user:hidden@example.org\"",
            "base_url = \"http://example.org/hidden\"",
            "inject_as = \"hidden\"",
        ] {
            let error = config(&format!("[auth.profiles.work]\n{body}\n")).unwrap_err();
            assert!(!format!("{error:#}").contains("hidden"), "{error:#}");
        }
        let error = config("[auth.profiles.work]\napi_key = \"x\"").unwrap_err();
        assert!(format!("{error:#}").contains("api_key"), "{error:#}");
    }
    #[test]
    fn endpoints() {
        for url in [
            "https://api.example.org/v1",
            "http://127.0.0.1:8080",
            "http://localhost:1/v1",
            "http://[::1]:80/",
        ] {
            assert!(endpoint(url), "{url}");
        }
        for url in [
            "http://127.0.0.1.example.org",
            "http://localhost@example.org",
            "ftp://x",
            "https://",
            "https://a b",
        ] {
            assert!(!endpoint(url), "{url}");
        }
    }
    #[test]
    fn the_subscription_is_the_default_and_profiles_are_explicit() -> Result<()> {
        // A variable that every test has.
        let value = std::env::var("HOME")?;
        let cfg = config(
            "[auth.profiles.work]\nkey_env = \"HOME\"\nharness = \"claude\"\nmodel = \"m\"\nmax_budget_usd = 2.5\n\
             [auth.profiles.any]\nkey_env = \"HOME\"\n[auth.profiles.lost]\nkey_env = \"NOT_SET_ANYWHERE\"\n\
             [auth.default]\ngemini = \"any\"\n[harnesses.mine]\ncommand = [\"x\"]\nauth = \"any\"\n",
        )?;
        let claude = Harness::resolve(&cfg, "claude")?;
        let mut choice = Choice::default();
        let account = cfg.account(&claude, &choice)?;
        assert_eq!((account.mode, account.key), (AuthMode::Subscription, None));

        choice.profile = Some("work".into());
        let account = cfg.account(&claude, &choice)?;
        assert_eq!(account.mode, AuthMode::Api);
        let (variable, key) = account.key.clone().unwrap();
        assert_eq!(
            (variable.as_str(), key.expose()),
            ("ANTHROPIC_API_KEY", value.as_str())
        );
        assert_eq!(account.max_budget_usd, Some(2.5));
        assert!(!format!("{account:?}").contains(&value));
        let codex = Harness::resolve(&cfg, "codex")?;
        assert!(cfg.account(&codex, &choice).is_err());
        choice.profile = Some("lost".into());
        let error = cfg.account(&claude, &choice).unwrap_err().to_string();
        assert!(error.contains("NOT_SET_ANYWHERE"));
        choice.mode = Some(AuthMode::Subscription);
        assert!(cfg.account(&claude, &choice).is_err());

        // Defaults from the configuration, which the command line can undo.
        for (name, variable) in [("gemini", "GEMINI_API_KEY"), ("mine", "HOME")] {
            let harness = Harness::resolve(&cfg, name)?;
            let account = cfg.account(&harness, &Choice::default())?;
            assert_eq!(account.key.unwrap().0, variable);
            let choice = Choice {
                mode: Some(AuthMode::Subscription),
                ..Default::default()
            };
            assert_eq!(cfg.account(&harness, &choice)?.mode, AuthMode::Subscription);
        }
        assert!(Harness::resolve(&cfg, "other").is_err());
        Ok(())
    }
    #[test]
    fn mistakes_in_names_are_found_early() {
        for text in [
            "[auth.default]\nclaude = \"missing\"",
            "[auth.default]\nnobody = \"subscription\"",
            "[harnesses.claude]\ncommand = [\"x\"]",
            "[harnesses.mine]\ncommand = []",
            "[harnesses.\"-x\"]\ncommand = [\"x\"]",
            "[harnesses.mine]\ncommand = [\"x\"]\nauth = \"missing\"",
            "[harnesses.mine]\ncommand = [\"x\"]\nsandbox = \"none\"",
            "[presets.claude]\nkeychain = \"all\"",
            "[presets.nobody]\nread = []",
        ] {
            assert!(config(text).is_err(), "{text}");
        }
    }
}
