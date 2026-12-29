//! `ah claude ...` runs the command line of an agent. Its arguments belong to the
//! agent, except for the few options of the hub that are recognized among them.
use anyhow::{Context, Result, ensure};
use clap::{ArgAction, CommandFactory};
use hub_acp::{accounts, relay};
use hub_schema::{Config, Harness, HarnessKind};
use std::{io::IsTerminal, path::Path, process::ExitCode};

/// Options that may follow the name of the agent. The others, such as `--sandbox`,
/// have another meaning for some agents and have to come before the name.
const ANYWHERE: &[&str] = &[
    "add-dir",
    "allow-read",
    "auth",
    "capsule",
    "max-budget-usd",
    "net",
    "no-sandbox",
    "profile",
];

/// An agent to start, with its own arguments.
#[derive(Debug, PartialEq, Eq)]
pub struct Agent {
    pub name: String,
    pub args: Vec<String>,
}
/// Separates the arguments of the hub, for clap, from those of an agent.
pub fn split(all: Vec<String>) -> Result<(Vec<String>, Option<Agent>)> {
    let cli = crate::Cli::command();
    let takes_value = |option: &str| {
        cli.get_arguments().any(|a| {
            a.get_long() == Some(option)
                && matches!(a.get_action(), ArgAction::Set | ArgAction::Append)
        })
    };
    let mut at = 1;
    while let Some(arg) = all.get(at).filter(|a| a.starts_with('-') && *a != "--") {
        let value = arg.strip_prefix("--").is_some_and(takes_value);
        at += 1 + usize::from(value);
    }
    let Some(name) = all.get(at) else {
        return Ok((all, None));
    };
    let builtin = name == "help"
        || name.starts_with('-')
        || cli
            .get_subcommands()
            .any(|c| c.get_name() == name || c.get_all_aliases().any(|a| a == name));
    if builtin {
        return Ok((all, None));
    }
    let (mut own, mut args) = (all[..at].to_vec(), vec![]);
    let mut rest = all[at + 1..].iter();
    while let Some(arg) = rest.next() {
        if arg == "--" {
            // The agent may give this separator a meaning too.
            args.push(arg.clone());
            args.extend(rest.cloned());
            break;
        }
        let option = arg.strip_prefix("--").unwrap_or_default();
        let key = option.split('=').next().unwrap_or_default();
        if !ANYWHERE.contains(&key) {
            args.push(arg.clone());
            continue;
        }
        own.push(arg.clone());
        if takes_value(option) {
            own.push(
                rest.next()
                    .with_context(|| format!("{arg} needs a value"))?
                    .clone(),
            );
        }
    }
    Ok((
        own,
        Some(Agent {
            name: name.clone(),
            args,
        }),
    ))
}

/// Refuses to start agents from inside an agent, without end and without a sandbox.
pub fn outermost() -> Result<()> {
    ensure!(
        std::env::var_os(relay::VARIABLE).is_none(),
        "this is an agent that ah started. It can start another one with the delegate tool of agenthub"
    );
    Ok(())
}
pub fn handoff_prompt(id: &str) -> String {
    format!(
        "Read the handoff capsule {id} with the capsule_read tool of agenthub and continue its goal."
    )
}
/// Adds the prompt that makes an agent continue from a capsule.
pub fn handoff(cfg: &Config, h: &Harness, id: &str, args: &mut Vec<String>) -> Result<()> {
    hub_capsule::read(&hub_store::Store::open(&cfg.home)?, id)?;
    let text = handoff_prompt(id);
    match h.kind {
        Some(HarnessKind::ClaudeCode | HarnessKind::Codex) => args.push(text),
        Some(HarnessKind::GeminiCli) => args.extend(["-i".into(), text]),
        Some(HarnessKind::OpenCode) => args.push(format!("--prompt={text}")),
        None => {
            anyhow::bail!("--capsule works with claude, codex, opencode, gemini and antigravity")
        }
    }
    Ok(())
}
/// Runs an agent and passes its exit status on.
pub async fn run(cfg: &Config, agent: Agent, capsule: Option<&str>, raw: bool) -> Result<ExitCode> {
    let h = Harness::resolve(cfg, &agent.name)?;
    let mut args = agent.args;
    if let Some(id) = capsule {
        handoff(cfg, &h, id, &mut args)?;
    }
    let terminal = raw || std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let Some(ended) = hub_acp::launch(cfg, &h, args, terminal).await? else {
        return Ok(ExitCode::from(130));
    };
    if ended.success().is_err() {
        eprintln!("{ended}");
        use std::os::unix::process::ExitStatusExt;
        let status = ended.status;
        let code = status
            .code()
            .or_else(|| status.signal().map(|s| 128 + s))
            .and_then(|c| u8::try_from(c).ok())
            .filter(|c| *c != 0);
        return Ok(ExitCode::from(code.unwrap_or(1)));
    }
    Ok(ExitCode::SUCCESS)
}

/// Prints which account every agent uses, without any key or identity.
pub fn status(cfg: &Config, json: bool) -> Result<()> {
    let project: &Path = &std::env::current_dir()?;
    let v = accounts::status(cfg, project, true);
    if json {
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        print!("{}", accounts_text(&v));
    }
    Ok(())
}
pub fn accounts_text(v: &serde_json::Value) -> String {
    let mut out = String::new();
    let text = |v: &serde_json::Value| v.as_str().map(str::to_owned);
    for h in v["harnesses"].as_array().into_iter().flatten() {
        let account = match text(&h["profile"]).filter(|p| p != "subscription") {
            Some(profile) => format!("API key, profile {profile}"),
            None if h["auth_mode"] == "api_key" => "API key".into(),
            None => "subscription".into(),
        };
        let login = match (h["installed"] == true, text(&h["login"])) {
            (false, _) => ", not installed".into(),
            (true, Some(login)) => format!(", {login}"),
            (true, None) => String::new(),
        };
        out.push_str(&format!(
            "{:<10} {account}{login}\n",
            text(&h["harness"]).unwrap_or_default()
        ));
        for note in h["warnings"].as_array().into_iter().flatten() {
            out.push_str(&format!(
                "           warning: {}\n",
                text(note).unwrap_or_default()
            ));
        }
        if let Some(error) = text(&h["error"]) {
            out.push_str(&format!("           error: {error}\n"));
        }
    }
    for p in v["profiles"].as_array().into_iter().flatten() {
        let state = match p["key_present"].as_bool() {
            Some(true) => ", set",
            Some(false) => ", not set",
            None => "",
        };
        out.push_str(&format!(
            "profile {} takes its key from the {}{state}\n",
            text(&p["name"]).unwrap_or_default(),
            text(&p["key_from"])
                .unwrap_or_default()
                .trim_start_matches("the "),
        ));
    }
    let removed: Vec<_> = v["removed_variables"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str())
        .collect();
    if !removed.is_empty() {
        out.push_str(&format!(
            "Agents do not inherit {} from this shell unless their account needs it.\n",
            removed.join(", ")
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parts(line: &str) -> (String, Option<(String, String)>) {
        let all = line.split(' ').map(String::from).collect();
        let (own, agent) = split(all).unwrap();
        (own.join(" "), agent.map(|a| (a.name, a.args.join(" "))))
    }
    #[test]
    fn options_of_the_hub_and_of_the_agent() {
        for (line, own, agent) in [
            ("ah", "ah", None),
            ("ah --net deny stats", "ah --net deny stats", None),
            ("hub attach --raw claude", "hub attach --raw claude", None),
            ("ah claude", "ah", Some(("claude", ""))),
            (
                "ah claude -p hi --auth api --model x",
                "ah --auth api",
                Some(("claude", "-p hi --model x")),
            ),
            (
                "ah --clone codex --sandbox read-only --profile=work exec hi",
                "ah --clone --profile=work",
                Some(("codex", "--sandbox read-only exec hi")),
            ),
            (
                "ah --net localhost mine --no-sandbox -- --auth api",
                "ah --net localhost --no-sandbox",
                Some(("mine", "-- --auth api")),
            ),
        ] {
            let agent = agent.map(|(n, a)| (n.to_owned(), a.to_owned()));
            assert_eq!(parts(line), (own.to_owned(), agent), "{line}");
        }
        assert!(split(vec!["ah".into(), "claude".into(), "--auth".into()]).is_err());
    }
}
