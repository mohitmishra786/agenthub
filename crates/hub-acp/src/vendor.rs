//! What the command lines of the known harnesses differ in.
use anyhow::{Context, Result, ensure};
use hub_schema::{Account, AuthMode, Config, Harness, HarnessKind};
use serde_json::{Value, json};
use std::path::Path;

/// What an agent is started for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// The user's own command line.
    Direct,
    /// One prompt, answered as JSON.
    Prompt,
    Protocol,
}
/// Options and variables for one start.
#[derive(Debug, Default)]
pub(crate) struct Start {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// A variable that names a private file with this content.
    pub file: Option<(&'static str, String)>,
}

/// The program of Antigravity.
const AGY: &str = "agy";
/// The program behind `gemini`: Gemini CLI, or Antigravity if only that is there.
fn gemini(h: &Harness) -> &'static str {
    let installed = crate::accounts::installed;
    if h.name == hub_schema::auth::ANTIGRAVITY || !installed("gemini") && installed(AGY) {
        AGY
    } else {
        "gemini"
    }
}
/// Whether a command line of Gemini starts Antigravity.
fn is_agy(program: &str) -> bool {
    Path::new(program).file_name() == Some(AGY.as_ref())
}

pub(crate) fn protocol(cfg: &Config, h: &Harness) -> Option<Vec<String>> {
    if let Some(args) = cfg.acp.get(&h.name) {
        return Some(args.clone());
    }
    let args: &[&str] = match h.kind? {
        // Antigravity answers prompts itself.
        HarnessKind::GeminiCli if gemini(h) != "gemini" => return None,
        HarnessKind::GeminiCli => &["gemini", "--acp"],
        HarnessKind::OpenCode => &["opencode", "acp"],
        _ => return None,
    };
    Some(args.iter().map(|v| v.to_string()).collect())
}
/// The program of a harness, without options.
pub(crate) fn program(cfg: &Config, h: &Harness) -> Result<Vec<String>> {
    match h.kind {
        Some(HarnessKind::GeminiCli) => Ok(vec![gemini(h).into()]),
        Some(kind) => Ok(vec![kind.name().into()]),
        None => Ok(cfg
            .harnesses
            .get(&h.name)
            .context("unknown harness")?
            .command
            .clone()),
    }
}
/// A command that answers the prompt after it with JSON.
pub(crate) fn prompt(cfg: &Config, h: &Harness) -> Result<Vec<String>> {
    if let Some(args) = cfg.native.get(&h.name) {
        return Ok(args.clone());
    }
    let mut args = program(cfg, h)?;
    let confined = !cfg.unconfined;
    let more: &[&str] = match h.kind {
        // The sandbox decides what commands can do, and nobody is there to ask.
        Some(HarnessKind::ClaudeCode) if cfg.unattended && !cfg.read_only && confined => &[
            "-p",
            "--output-format",
            "json",
            "--permission-mode",
            "acceptEdits",
            "--allowedTools=Bash,mcp__agenthub",
        ],
        Some(HarnessKind::ClaudeCode) if cfg.unattended => &[
            "-p",
            "--output-format",
            "json",
            "--allowedTools=Bash(git diff:*),Bash(git log:*),Bash(git show:*),mcp__agenthub",
        ],
        Some(HarnessKind::ClaudeCode) => &["-p", "--output-format", "json"],
        Some(HarnessKind::Codex) => &["exec", "--json", "--skip-git-repo-check"],
        Some(HarnessKind::GeminiCli) if is_agy(&args[0]) => {
            if cfg.unattended && confined {
                &[
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "json",
                    "-p",
                ]
            } else {
                &["--output-format", "json", "-p"]
            }
        }
        Some(HarnessKind::GeminiCli) if cfg.unattended && confined => {
            &["--output-format", "json", "--approval-mode", "yolo", "-p"]
        }
        Some(HarnessKind::GeminiCli) => &["--output-format", "json", "-p"],
        Some(HarnessKind::OpenCode) if cfg.unattended && confined => {
            &["run", "--format", "json", "--auto"]
        }
        Some(HarnessKind::OpenCode) => &["run", "--format", "json"],
        None => &[],
    };
    args.extend(more.iter().map(|v| v.to_string()));
    Ok(args)
}
/// Whether the user's own arguments ask Claude for a single answer.
fn prints(args: &[String]) -> bool {
    args.iter()
        .take_while(|a| *a != "--")
        .any(|a| matches!(a.as_str(), "-p" | "--print"))
}
fn quoted(text: &str) -> String {
    // Strings of JSON are strings of TOML as well.
    Value::from(text).to_string()
}

/// Adds the options that the account, the sandbox and the hub need.
pub(crate) fn start(
    cfg: &Config,
    h: &Harness,
    account: &Account,
    mut args: Vec<String>,
    purpose: Purpose,
) -> Result<Start> {
    let mut start = Start::default();
    let confined = !cfg.unconfined && cfg.sandbox.is_none();
    let agy = is_agy(&args[0]);
    let known = h.kind.filter(|k| {
        Path::new(&args[0]).file_name() == Some(k.name().as_ref())
            || agy && *k == HarnessKind::GeminiCli
    });
    if let Some(limit) = account.max_budget_usd {
        let enforced = known == Some(HarnessKind::ClaudeCode)
            && (purpose == Purpose::Prompt || purpose == Purpose::Direct && prints(&args));
        if enforced {
            args.splice(1..1, ["--max-budget-usd".into(), limit.to_string()]);
        } else if known.is_some() || h.kind.is_none() {
            let why = if h.kind == Some(HarnessKind::ClaudeCode) {
                "Claude Code enforces --max-budget-usd only in one-shot runs (ah claude -p ...) and in delegate"
            } else {
                "only Claude Code can enforce --max-budget-usd"
            };
            ensure!(cfg.choice.max_budget_usd.is_none(), "{why}");
            hub_schema::notice(&format!(
                "warning: the spend cap of the profile has no effect, because {why}"
            ));
        }
    }
    let api = account.mode == AuthMode::Api;
    let mut options: Vec<String> = vec![];
    match known {
        Some(HarnessKind::ClaudeCode) => {
            if confined {
                // An update could not replace the program from inside.
                start.env.push(("DISABLE_AUTOUPDATER".into(), "1".into()));
            }
            for dir in &cfg.add_dirs {
                options.push(format!("--add-dir={}", dir.display()));
            }
        }
        Some(HarnessKind::Codex) => {
            let mut set = |key: &str, value: String| {
                options.extend(["-c".to_owned(), format!("{key}={value}")]);
            };
            let hub = std::env::current_exe()?;
            let hub = hub.to_str().context("non-UTF8 program")?;
            // Codex gives servers only the variables that it is told to.
            set(
                "mcp_servers.agenthub",
                format!(
                    "{{command={},args=[\"mcp\"],env_vars=[\"AGENTHUB_RELAY\"],tool_timeout_sec=900}}",
                    quoted(hub)
                ),
            );
            if confined {
                // Seatbelt cannot be nested, so the sandbox of the hub replaces its own.
                set("sandbox_mode", quoted("danger-full-access"));
            }
            if let (true, Some((variable, _))) = (api, &account.key) {
                let url = account
                    .base_url
                    .as_deref()
                    .unwrap_or("https://api.openai.com/v1");
                set(
                    "model_providers.agenthub",
                    format!(
                        "{{name=\"agenthub\",base_url={},env_key={},wire_api=\"responses\"}}",
                        quoted(url),
                        quoted(variable)
                    ),
                );
                set("model_provider", quoted("agenthub"));
                if let Some(model) = &account.model {
                    set("model", quoted(model));
                }
            }
            for dir in &cfg.add_dirs {
                options.push(format!("--add-dir={}", dir.display()));
            }
            if confined {
                options.push("--no-daemon".into());
            }
        }
        Some(HarnessKind::OpenCode) => {
            if confined {
                // The background service runs commands outside of the sandbox.
                let at = match args.get(1).map(String::as_str) {
                    Some("run") => Some(2),
                    Some(
                        "upgrade" | "update" | "uninstall" | "acp" | "api" | "debug" | "auth"
                        | "mcp" | "plugin" | "models" | "stats" | "mini" | "session" | "service"
                        | "reload" | "machine" | "pair" | "serve",
                    ) => None,
                    _ => Some(1),
                };
                if let Some(at) = at {
                    args.insert(at, "--standalone".into());
                }
            }
            if let (true, Some((variable, _))) = (api, &account.key) {
                let mut settings = json!({});
                if let Some(model) = &account.model {
                    let (provider, _) = model.split_once('/').context(
                        "the model of an opencode profile needs its provider, as in anthropic/<model>",
                    )?;
                    // A reference, so that the key is in one variable only.
                    let mut options = json!({"apiKey": format!("{{env:{variable}}}")});
                    if let Some(url) = &account.base_url {
                        options["baseURL"] = json!(url);
                    }
                    settings["model"] = json!(model);
                    settings["provider"][provider]["options"] = options;
                } else {
                    ensure!(
                        account.base_url.is_none(),
                        "an opencode profile with base_url needs a model, as in anthropic/<model>"
                    );
                }
                start
                    .env
                    .push(("OPENCODE_CONFIG_CONTENT".into(), settings.to_string()));
            }
        }
        Some(HarnessKind::GeminiCli) if agy => {
            if confined {
                // The shared server runs commands outside of the sandbox.
                options.push("--no-server".into());
            }
            for dir in &cfg.add_dirs {
                options.push(format!("--add-dir={}", dir.display()));
            }
        }
        Some(HarnessKind::GeminiCli) => {
            if confined {
                start.env.push(("GEMINI_SANDBOX".into(), "false".into()));
            }
            if api {
                // Overrides a login that the user chose in the settings.
                start.file = Some((
                    "GEMINI_CLI_SYSTEM_SETTINGS_PATH",
                    json!({"security":{"auth":{"selectedType":"gemini-api-key"}}}).to_string(),
                ));
            }
            for dir in &cfg.add_dirs {
                options.push(format!("--include-directories={}", dir.display()));
            }
        }
        None => {}
    }
    args.splice(1..1, options);
    start.args = args;
    Ok(start)
}

/// The answer in the output of a one-shot run.
pub(crate) fn answer(output: &str) -> Result<String> {
    let mut answer = String::new();
    let mut rest = output;
    while !rest.trim_start().is_empty() {
        let mut values = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
        while let Some(Ok(v)) = values.next() {
            let text = |path: &str| v.pointer(path).and_then(Value::as_str);
            let kind = text("/type").unwrap_or_default();
            let failure = match kind {
                "error" | "turn.failed" => true,
                _ => v["is_error"] == true || v["error"].is_object(),
            };
            if failure {
                let reason = [
                    "/result",
                    "/error/message",
                    "/error/data/message",
                    "/message",
                ]
                .iter()
                .find_map(|p| text(p))
                .unwrap_or("it gave no reason");
                anyhow::bail!("the agent reported an error: {}", hub_redact::clean(reason));
            }
            // Codex also reports its reasoning and every command as an item.
            if kind.starts_with("item.") && text("/item/type") != Some("agent_message")
                || matches!(kind, "item.started" | "item.updated")
            {
                continue;
            }
            for path in ["/result", "/response", "/item/text", "/part/text", "/text"] {
                if let Some(s) = text(path) {
                    if !answer.is_empty() && path == "/item/text" {
                        answer.push('\n');
                    }
                    answer.push_str(s);
                    break;
                }
            }
        }
        // Whatever is not JSON is a notice for people.
        let used = values.byte_offset();
        rest = rest[used..].split_once('\n').map_or("", |(_, rest)| rest);
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hub_schema::auth::Secret;
    fn api(url: Option<&str>, model: Option<&str>) -> Account {
        Account {
            mode: AuthMode::Api,
            key: Some(("WORK_KEY".into(), Secret::new("sk-dummy"))),
            base_url: url.map(Into::into),
            model: model.map(Into::into),
            ..Default::default()
        }
    }
    fn run(cfg: &Config, h: HarnessKind, account: &Account, args: &[&str]) -> Result<Start> {
        let mut all = vec![h.name().to_owned()];
        all.extend(args.iter().map(|a| a.to_string()));
        start(cfg, &h.into(), account, all, Purpose::Direct)
    }
    #[test]
    fn keys_never_become_arguments_or_settings() -> Result<()> {
        let cfg = Config::default();
        let account = api(Some("http://127.0.0.1:9"), Some("openai/m"));
        for h in [
            HarnessKind::ClaudeCode,
            HarnessKind::Codex,
            HarnessKind::GeminiCli,
            HarnessKind::OpenCode,
        ] {
            let s = run(&cfg, h, &account, &["hello"])?;
            assert!(!format!("{s:?}").contains("sk-dummy"), "{s:?}");
            assert_eq!(s.args.last().unwrap(), "hello");
        }
        let s = run(&cfg, HarnessKind::Codex, &account, &[])?;
        assert!(s.args.iter().any(|a| a.contains("env_key=\"WORK_KEY\"")));
        let s = run(&cfg, HarnessKind::OpenCode, &account, &["run", "hello"])?;
        assert_eq!(s.args[..3], ["opencode", "run", "--standalone"]);
        assert!(s.env[0].1.contains("{env:WORK_KEY}"));
        assert!(run(&cfg, HarnessKind::OpenCode, &api(None, Some("m")), &[]).is_err());
        let s = run(
            &cfg,
            HarnessKind::OpenCode,
            &Account::default(),
            &["models"],
        )?;
        assert_eq!(s.args, ["opencode", "models"]);
        Ok(())
    }
    #[test]
    fn spend_caps_are_enforced_or_refused() -> Result<()> {
        let mut cfg = Config::default();
        cfg.choice.max_budget_usd = Some(0.5);
        let account = Account {
            max_budget_usd: Some(0.5),
            ..Default::default()
        };
        let s = run(&cfg, HarnessKind::ClaudeCode, &account, &["-p", "hi"])?;
        assert_eq!(s.args[..3], ["claude", "--max-budget-usd", "0.5"]);
        for (h, args) in [
            (HarnessKind::ClaudeCode, &["hi", "--", "-p"][..]),
            (HarnessKind::Codex, &["exec", "hi"]),
        ] {
            let error = run(&cfg, h, &account, args).unwrap_err().to_string();
            assert!(error.contains("--max-budget-usd"), "{error}");
        }
        Ok(())
    }
    #[test]
    fn answers_of_every_harness() -> Result<()> {
        let codex = "Reading input\n{\"type\":\"thread.started\"}\n{\"type\":\"item.completed\",\"item\":{\"type\":\"reasoning\",\"text\":\"hm\"}}\n{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"done\"}}\n";
        let opencode = "{\"type\":\"step_start\"}\n{\"type\":\"text\",\"part\":{\"text\":\"do\"}}\n{\"type\":\"text\",\"part\":{\"text\":\"ne\"}}\n";
        for output in [
            codex,
            opencode,
            "{\"type\":\"result\",\"is_error\":false,\"result\":\"done\"}",
            "{\n  \"response\": \"done\",\n  \"stats\": {}\n}\n",
        ] {
            assert_eq!(answer(output)?, "done", "{output}");
        }
        for output in [
            "{\"type\":\"result\",\"is_error\":true,\"result\":\"limit reached\"}",
            "{\"type\":\"turn.failed\",\"error\":{\"message\":\"limit reached\"}}",
            "{\"type\":\"error\",\"error\":{\"data\":{\"message\":\"limit reached\"}}}",
            "{\"error\":{\"message\":\"limit reached\"}}",
        ] {
            assert!(
                answer(output)
                    .unwrap_err()
                    .to_string()
                    .contains("limit reached")
            );
        }
        Ok(())
    }
}
