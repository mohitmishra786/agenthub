//! Explains which account a harness will use. Reads only names, modes and dates.
//! Values of keys and tokens never leave the functions here.
use crate::vendor;
use hub_schema::{AuthMode, Choice, Config, Harness, HarnessKind, auth::BILLING};
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const KINDS: [HarnessKind; 4] = [
    HarnessKind::ClaudeCode,
    HarnessKind::Codex,
    HarnessKind::OpenCode,
    HarnessKind::GeminiCli,
];
/// Claude Code renews its login about every eight hours.
const LOGIN_AGE: Duration = Duration::from_secs(7 * 3600);

pub(crate) fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}
pub(crate) fn folder(variable: &str, default: &str) -> PathBuf {
    env::var_os(variable)
        .filter(|v| !v.is_empty())
        .map_or_else(|| home().join(default), PathBuf::from)
}
pub(crate) fn read(path: &Path) -> Option<String> {
    let meta = path.metadata().ok()?;
    (meta.is_file() && meta.len() < 4 << 20).then(|| fs::read_to_string(path).ok())?
}
fn json(path: &Path) -> Option<Value> {
    serde_json::from_str(&read(path)?).ok()
}
fn filled(v: &Value) -> bool {
    v.as_str().is_some_and(|s| !s.is_empty())
}
/// Billing variables that a `.env` file sets.
fn dotenv(path: &Path) -> Vec<&'static str> {
    let text = read(path).unwrap_or_default();
    BILLING
        .iter()
        .copied()
        .filter(|name| {
            text.lines().any(|line| {
                let line = line.trim_start();
                let line = line.strip_prefix("export ").unwrap_or(line);
                line.split_once('=')
                    .is_some_and(|(key, value)| key.trim() == *name && !value.trim().is_empty())
            })
        })
        .collect()
}

/// Settings that make a harness use an API account although nobody chose one with
/// `ah`. They belong to the vendor's program, so they are reported and not changed.
pub fn conflicts(kind: HarnessKind, project: &Path) -> Vec<String> {
    let mut found = vec![];
    let mut env_files = vec![project.join(".env")];
    match kind {
        HarnessKind::ClaudeCode => {
            let user = folder("CLAUDE_CONFIG_DIR", ".claude");
            for file in [
                PathBuf::from("/Library/Application Support/ClaudeCode/managed-settings.json"),
                user.join("settings.json"),
                user.join("settings.local.json"),
                project.join(".claude/settings.json"),
                project.join(".claude/settings.local.json"),
            ] {
                let Some(v) = json(&file) else { continue };
                if filled(&v["apiKeyHelper"]) {
                    found.push(format!(
                        "apiKeyHelper in {} supplies an API key",
                        file.display()
                    ));
                }
                for name in BILLING {
                    if filled(&v["env"][name]) {
                        found.push(format!("{} sets {name}", file.display()));
                    }
                }
                if v["forceLoginMethod"] == "console" {
                    found.push(format!("{} requires a Console (API) login", file.display()));
                }
            }
        }
        HarnessKind::Codex => {
            let dir = folder("CODEX_HOME", ".codex");
            if let Some(v) = json(&dir.join("auth.json"))
                && (v["auth_mode"]
                    .as_str()
                    .is_some_and(|m| m.eq_ignore_ascii_case("apikey"))
                    || filled(&v["OPENAI_API_KEY"]) && !v["tokens"].is_object())
            {
                found.push(
                    "Codex is signed in with an API key. `codex login` switches to ChatGPT".into(),
                );
            }
            let config = read(&dir.join("config.toml"))
                .and_then(|text| text.parse::<toml::Table>().ok())
                .unwrap_or_default();
            let text = |key: &str| config.get(key).and_then(|v| v.as_str());
            for (key, usual) in [
                ("model_provider", "openai"),
                ("preferred_auth_method", "chatgpt"),
                ("forced_login_method", "chatgpt"),
                ("openai_base_url", ""),
            ] {
                if text(key).is_some_and(|v| v != usual) {
                    found.push(format!(
                        "{key} in Codex's config.toml selects another account or server"
                    ));
                }
            }
            env_files.push(dir.join(".env"));
        }
        HarnessKind::GeminiCli => {
            let dir = folder("GEMINI_CLI_HOME", "").join(".gemini");
            if let Some(mode) = json(&dir.join("settings.json")).and_then(|v| {
                Some(
                    v.pointer("/security/auth/selectedType")?
                        .as_str()?
                        .to_owned(),
                )
            }) && matches!(mode.as_str(), "gemini-api-key" | "vertex-ai")
            {
                found.push(format!(
                    "Gemini's settings select {mode} and not a Google login"
                ));
            }
            env_files.extend([
                project.join(".gemini/.env"),
                dir.join(".env"),
                home().join(".env"),
            ]);
        }
        HarnessKind::OpenCode => {}
    }
    for file in env_files {
        for name in dotenv(&file) {
            found.push(format!(
                "{} sets {name}, which the harness may load",
                file.display()
            ));
        }
    }
    found
}

/// How long ago Claude Code last saved its login. Asks for the attributes of the
/// item only, which never include the login.
fn login_age() -> Option<Duration> {
    if !cfg!(target_os = "macos") || env::var_os("CLAUDE_CONFIG_DIR").is_some() {
        return None;
    }
    let out = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", "Claude Code-credentials"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find(|l| l.contains("\"mdat\""))?;
    let stamp = line.rsplit_once("  \"")?.1.get(..14)?;
    let saved = epoch(stamp)?;
    Some(Duration::from_secs(
        u64::try_from(hub_schema::now() - saved).unwrap_or(0),
    ))
}
/// Seconds of a time such as 20261229052924 in UTC.
fn epoch(stamp: &str) -> Option<i64> {
    let part = |a: usize, b: usize| stamp.get(a..b)?.parse::<i64>().ok();
    let (y, m, d) = (part(0, 4)?, part(4, 6)?, part(6, 8)?);
    let (y, m) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + d - 1 - 719_468;
    Some(days * 86_400 + part(8, 10)? * 3600 + part(10, 12)? * 60 + part(12, 14)?)
}
/// Warns about what the start of an agent may cost: money, or its login.
pub(crate) fn warn(cfg: &Config, h: &Harness, mode: AuthMode, keychain: &str, project: &Path) {
    let Some(kind) = h.kind.filter(|_| mode == AuthMode::Subscription) else {
        return;
    };
    for text in conflicts(kind, project) {
        hub_schema::notice(&format!(
            "warning: {} may not use your subscription: {text}",
            h.name
        ));
    }
    if kind == HarnessKind::ClaudeCode
        && !cfg.unconfined
        && keychain == "read"
        && login_age().is_some_and(|age| age > LOGIN_AGE)
    {
        hub_schema::notice(
            "warning: Claude Code will soon renew its login, which the sandbox does not let it save. \
             Run `claude` once without ah first, or set keychain = \"write\" in [presets.claude]",
        );
    }
}

/// The output of a command that answers with a few lines, or nothing if it hangs.
fn answer(mut cmd: Command, limit: Duration) -> Option<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let start = Instant::now();
    while child.try_wait().ok()?.is_none() {
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
    child.wait_with_output().ok()
}

/// Runs the vendor's own status command. Its output may name the user, so only the
/// kind of login is taken from it.
fn login(kind: HarnessKind) -> Option<String> {
    let (program, args): (_, &[&str]) = match kind {
        HarnessKind::ClaudeCode => ("claude", &["auth", "status", "--json"]),
        HarnessKind::Codex => ("codex", &["login", "status"]),
        _ => return None,
    };
    let mut cmd = Command::new(program);
    cmd.args(args);
    for name in BILLING {
        cmd.env_remove(name);
    }
    let Some(out) = answer(cmd, Duration::from_secs(10)) else {
        return Some("login unknown, because its CLI does not answer".into());
    };
    let text = String::from_utf8_lossy(&out.stdout);
    if kind == HarnessKind::ClaudeCode {
        let v: Value = serde_json::from_str(&text).ok()?;
        return Some(match (v["loggedIn"].as_bool()?, v["authMethod"].as_str()) {
            (false, _) => "not signed in".into(),
            (true, Some("claude.ai")) => "signed in with a Claude subscription".into(),
            (true, _) => "signed in, but not with a Claude subscription".into(),
        });
    }
    let text = format!("{text}{}", String::from_utf8_lossy(&out.stderr));
    Some(
        if text.contains("Logged in using ChatGPT") {
            "signed in with ChatGPT"
        } else if text.contains("Logged in") {
            "signed in with an API key"
        } else {
            "not signed in"
        }
        .into(),
    )
}
pub fn installed(program: &str) -> bool {
    env::split_paths(&env::var_os("PATH").unwrap_or_default()).any(|d| d.join(program).is_file())
}
/// Everything that `ah` can start.
fn names(cfg: &Config) -> impl Iterator<Item = String> {
    KINDS
        .iter()
        .map(|k| k.name().to_owned())
        .chain([hub_schema::auth::ANTIGRAVITY.to_owned()])
        .chain(cfg.harnesses.keys().cloned())
}
/// Every harness and whether its program is there.
pub fn available(cfg: &Config) -> Vec<(String, bool)> {
    let present = |name: &str| {
        let program = Harness::resolve(cfg, name).and_then(|h| vendor::program(cfg, &h));
        program.is_ok_and(|p| p.first().is_some_and(|p| installed(p)))
    };
    names(cfg).map(|n| (n.clone(), present(&n))).collect()
}
/// The account of every harness, for people and programs. `probe` also asks the
/// installed command lines whether they are signed in.
pub fn status(cfg: &Config, project: &Path, probe: bool) -> Value {
    let mut rows = vec![];
    for name in names(cfg) {
        let Ok(h) = Harness::resolve(cfg, &name) else {
            continue;
        };
        let account = cfg.account(&h, &Choice::default());
        let program = vendor::program(cfg, &h).unwrap_or_default();
        let program = program.into_iter().next().unwrap_or_default();
        let present = installed(&program);
        let mode = match &account {
            Ok(account) => account.mode,
            // Only an API account can be incomplete.
            Err(_) => AuthMode::Api,
        };
        rows.push(serde_json::json!({
            "harness": name,
            "installed": present,
            "program": program,
            "auth_mode": mode.name(),
            "profile": account.as_ref().ok().and_then(|a| a.profile.clone())
                .or_else(|| cfg.auth.default.get(&name).cloned()),
            "login": h.kind.filter(|_| probe && present).and_then(login),
            "error": account.err().map(|e| hub_redact::clean(&format!("{e:#}"))),
            "warnings": h.kind.filter(|_| mode == AuthMode::Subscription)
                .map(|k| conflicts(k, project)).unwrap_or_default(),
        }));
    }
    let profiles: Vec<Value> = cfg
        .auth
        .profiles
        .iter()
        .map(|(name, p)| {
            let ready = p
                .key_env
                .as_ref()
                .map(|v| env::var_os(v).is_some_and(|v| !v.is_empty()));
            serde_json::json!({
                "name": name,
                "harness": p.harness,
                "key_from": p.key_env.as_ref().map(|v| format!("environment variable {v}"))
                    .or_else(|| p.keychain.as_ref().map(|_| "Keychain".into()))
                    .unwrap_or_else(|| "the usual variable of the harness".into()),
                "key_present": ready,
                "base_url": p.base_url,
                "model": p.model,
                "max_budget_usd": p.max_budget_usd,
            })
        })
        .collect();
    let removed: Vec<&str> = BILLING
        .iter()
        .copied()
        .filter(|n| env::var_os(n).is_some_and(|v| !v.is_empty()))
        .collect();
    serde_json::json!({"version":1,"harnesses":rows,"profiles":profiles,"removed_variables":removed})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_hanging_command_is_ended() {
        let sh = |script: &str| {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script]);
            cmd
        };
        let out = answer(sh("echo yes"), Duration::from_secs(30)).unwrap();
        assert_eq!(out.stdout, b"yes\n");
        assert!(answer(sh("exec sleep 30"), Duration::from_millis(50)).is_none());
    }
    #[test]
    fn times_of_the_keychain() {
        assert_eq!(epoch("19700101000000"), Some(0));
        assert_eq!(epoch("20000229235959"), Some(951_868_799));
        assert_eq!(epoch("20261229052924"), Some(1_798_522_164));
        assert_eq!(epoch("short"), None);
    }
    #[test]
    fn env_files_are_reported_by_name() -> std::io::Result<()> {
        let t = tempfile::tempdir()?;
        fs::write(
            t.path().join(".env"),
            "# OPENAI_API_KEY=x\nexport ANTHROPIC_API_KEY=hidden-value\nGEMINI_API_KEY=\nOTHER=1\n",
        )?;
        assert_eq!(dotenv(&t.path().join(".env")), ["ANTHROPIC_API_KEY"]);
        fs::create_dir(t.path().join(".claude"))?;
        fs::write(
            t.path().join(".claude/settings.json"),
            r#"{"apiKeyHelper":"echo hidden-value","env":{"ANTHROPIC_BASE_URL":"https://hidden-value"}}"#,
        )?;
        let found = conflicts(HarnessKind::ClaudeCode, t.path());
        let found: Vec<_> = found
            .iter()
            .filter(|f| f.contains(t.path().to_str().unwrap()))
            .collect();
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(!format!("{found:?}").contains("hidden-value"));
        Ok(())
    }
}
