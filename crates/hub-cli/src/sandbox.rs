//! `ah sandbox` shows what the agents can reach and opens a path or a host for them.
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use hub_acp::servers::short;
use hub_capsule::{egress, preset};
use hub_schema::{Account, Config, Harness, HarnessKind};
use serde_json::{Value, json};
use std::{
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
};

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub enum Sandbox {
    /// Show the files and the network of every agent in this folder.
    Status {
        /// Only this agent.
        harness: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Open a path or a host for all agents, after showing the change of config.toml.
    Allow(Allow),
}
#[derive(Debug, PartialEq, Eq, Args)]
pub struct Allow {
    /// File or folder that agents may read.
    #[arg(required_unless_present = "host", conflicts_with = "host")]
    path: Option<PathBuf>,
    /// Let agents change it too.
    #[arg(long, conflicts_with = "host")]
    write: bool,
    /// Host for agents with the network `allowlist`, as in example.org, *.example.org
    /// or localhost:3000.
    #[arg(long, value_name = "HOST")]
    host: Option<String>,
    /// Do not ask.
    #[arg(long)]
    yes: bool,
}

pub fn run(command: Sandbox) -> Result<()> {
    match command {
        Sandbox::Status { harness, json } => {
            let v = status(&Config::load()?, harness.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                print!("{}", text(&v));
            }
            Ok(())
        }
        Sandbox::Allow(plan) => allow(plan),
    }
}
fn status(cfg: &Config, only: Option<&str>) -> Result<Value> {
    let dir = std::env::current_dir()?;
    let mut all: Vec<Harness> = hub_adapters::discovery::HARNESSES.map(Harness::from).into();
    all.extend(cfg.harnesses.keys().map(|name| Harness {
        name: name.clone(),
        kind: None,
    }));
    if let Some(name) = only {
        let name = HarnessKind::parse(name).map_or_else(|_| name.to_owned(), |k| k.name().into());
        all.retain(|h| h.name == name);
        ensure!(!all.is_empty(), "unknown agent `{name}`");
    }
    let agents = all.iter().map(|h| {
        // The address is part of the settings. Its key is not needed here.
        let profile = cfg.auth.default.get(&h.name);
        let account = Account {
            base_url: profile
                .and_then(|p| cfg.auth.profiles.get(p))
                .and_then(|p| p.base_url.clone()),
            ..Default::default()
        };
        preset::describe(cfg, h, &account, &dir)
            .unwrap_or_else(|e| json!({"agent":h.name,"error":format!("{e:#}")}))
    });
    let log = std::fs::read_to_string(egress::log(cfg)).unwrap_or_default();
    let mut refused: Vec<Value> = log
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|v: &Value| {
            only.is_none() || v["agent"].as_str() == all.first().map(|h| h.name.as_str())
        })
        .take(200)
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    refused.retain(|v| seen.insert(format!("{} {}", v["agent"], v["host"])));
    refused.truncate(10);
    Ok(json!({
        "seatbelt": cfg!(target_os = "macos") && Path::new("/usr/bin/sandbox-exec").exists(),
        "agents": agents.collect::<Vec<_>>(),
        "refused": refused,
    }))
}
fn text(v: &Value) -> String {
    let word = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let mut out = String::new();
    if v["seatbelt"] != true {
        out.push_str(
            "The sandbox of macOS is missing. Agents do not start without --no-sandbox.\n",
        );
    }
    for a in v["agents"].as_array().into_iter().flatten() {
        out.push_str(&format!("{}\n", word(&a["agent"])));
        if a["error"].is_string() {
            out.push_str(&format!("  error     {}\n", word(&a["error"])));
            continue;
        }
        let paths = |key: &str| {
            let all = a[key].as_array().into_iter().flatten();
            all.map(|p| short(Path::new(&word(p))))
                .collect::<Vec<_>>()
                .join(", ")
        };
        for (label, key) in [("changes", "write"), ("reads", "read"), ("never", "deny")] {
            out.push_str(&format!("  {label:<9} {}\n", paths(key)));
        }
        let local = if a["network"] == hub_schema::egress::MODE && a["local_servers"] == true {
            ", and servers on this Mac, because its own one uses a changing port"
        } else {
            ""
        };
        out.push_str(&format!("  network   {}{local}\n", word(&a["network"])));
        let hosts: Vec<_> = a["hosts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(word)
            .collect();
        if !hosts.is_empty() {
            out.push_str(&format!("  hosts     {}\n", hosts.join(", ")));
        }
        out.push_str(&format!("  keychain  {}\n", word(&a["keychain"])));
    }
    let refused = v["refused"].as_array().map_or(&[][..], Vec::as_slice);
    if !refused.is_empty() {
        out.push_str("Refused by the allowlist, the latest first:\n");
        for r in refused {
            out.push_str(&format!(
                "  {:<9} {} ({})\n",
                word(&r["agent"]),
                word(&r["host"]),
                word(&r["reason"])
            ));
        }
    }
    out.push_str(
        "`ah sandbox allow PATH` opens a file or folder, `ah sandbox allow --host HOST` a host.\n",
    );
    out
}

/// Folders with credentials, and everything around them.
fn refuse_secrets(path: &Path, home: &Path, own: &Path) -> Result<()> {
    let secret = [".ssh", ".aws", ".gnupg", "Library/Keychains"].map(|name| home.join(name));
    for dir in secret.iter().map(PathBuf::as_path).chain([home, own]) {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.into());
        ensure!(
            !dir.starts_with(path),
            "{} contains {}, which agents never get. Name a folder inside it",
            path.display(),
            dir.display()
        );
        ensure!(
            dir == home || !path.starts_with(&dir),
            "{} is protected, and no setting opens it",
            path.display()
        );
    }
    Ok(())
}
fn allow(plan: Allow) -> Result<()> {
    ensure!(
        std::env::var_os(hub_acp::relay::VARIABLE).is_none(),
        "an agent cannot open its own sandbox. Run this in a normal terminal"
    );
    let home = Config::location()?;
    let (key, value) = match (&plan.path, &plan.host) {
        (_, Some(host)) => {
            hub_schema::egress::check(std::slice::from_ref(host))?;
            ("allow_hosts", host.clone())
        }
        (Some(path), None) => {
            let real = path
                .canonicalize()
                .with_context(|| format!("{}: no such file or folder", path.display()))?;
            let user = PathBuf::from(std::env::var_os("HOME").context("missing HOME")?);
            refuse_secrets(&real, &user.canonicalize()?, &home)?;
            let key = if plan.write {
                "harness_write"
            } else {
                "harness_read"
            };
            let real = real.to_str().context("paths have to be UTF-8")?;
            (key, real.to_owned())
        }
        (None, None) => unreachable!("clap requires one"),
    };
    // Creates the file on the first use, and refuses one that is not valid.
    Config::open(home.clone())?;
    let file = home.join("config.toml");
    let old = std::fs::read_to_string(&file)?;
    let Some(new) = add(&old, key, &value)? else {
        println!("{value} is in {key} already.");
        return Ok(());
    };
    println!("{}\n{}", file.display(), diff(&old, &new));
    if !plan.yes {
        ensure!(
            std::io::stdin().is_terminal(),
            "nothing was changed. Confirm with --yes, or run this in a terminal"
        );
        print!("Write this change? [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("Nothing was changed.");
            return Ok(());
        }
    }
    ensure!(
        std::fs::read_to_string(&file)? == old,
        "config.toml has changed meanwhile. Try again"
    );
    hub_schema::atomic_write(&file, new.as_bytes())?;
    println!("Written. Agents that start from now on can use it.");
    Ok(())
}
/// The settings with one more entry in a list at their top level. Everything else stays
/// as it is, including comments.
fn add(old: &str, key: &str, value: &str) -> Result<Option<String>> {
    let table: toml::Table = old.parse().ok().context("invalid config.toml")?;
    let quoted = toml::Value::String(value.into()).to_string();
    let mut expected = table.clone();
    let list = expected
        .entry(key)
        .or_insert_with(|| toml::Value::Array(vec![]))
        .as_array_mut()
        .with_context(|| format!("{key} is not a list"))?;
    if list.iter().any(|v| v.as_str() == Some(value)) {
        return Ok(None);
    }
    list.push(toml::Value::String(value.into()));
    let new = if table.contains_key(key) {
        // Try every bracket: the one that ends the list gives the expected settings.
        old.match_indices(']').find_map(|(at, _)| {
            let before = old[..at].trim_end();
            let gap = &old[before.len()..at];
            let new = match before.chars().last()? {
                '[' => format!("{before}{quoted}{}", &old[at..]),
                // A list with one entry per line keeps its form.
                ',' if gap.contains('\n') => format!("{before}\n    {quoted},{gap}{}", &old[at..]),
                ',' => format!("{before} {quoted}{}", &old[at..]),
                _ => format!("{before}, {quoted}{gap}{}", &old[at..]),
            };
            (new.parse::<toml::Table>().ok()? == expected).then_some(new)
        })
    } else {
        // Before the first table, because a key after it would belong to it.
        let mut at = 0;
        for line in old.split_inclusive('\n') {
            if line.trim_start().starts_with('[') && old[..at].parse::<toml::Table>().is_ok() {
                break;
            }
            at += line.len();
        }
        let gap = if at > 0 && !old[..at].ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let blank = if at < old.len() { "\n" } else { "" };
        let new = format!(
            "{}{gap}{key} = [{quoted}]\n{blank}{}",
            &old[..at],
            &old[at..]
        );
        (new.parse::<toml::Table>().ok().as_ref() == Some(&expected)).then_some(new)
    };
    new.map(Some).with_context(|| {
        format!("could not change the list by itself. Add {quoted} to {key} in config.toml")
    })
}
/// The lines that differ, with their neighbours.
fn diff(old: &str, new: &str) -> String {
    let (a, b): (Vec<_>, Vec<_>) = (old.lines().collect(), new.lines().collect());
    let start = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
    let end = a[start..]
        .iter()
        .rev()
        .zip(b[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let from = start.saturating_sub(2);
    let mut out = format!("@@ line {} @@\n", start + 1);
    let mut put = |mark: &str, lines: &[&str]| {
        for line in lines {
            out.push_str(&format!("{mark}{line}\n"));
        }
    };
    put(" ", &a[from..start]);
    put("-", &a[start..a.len() - end]);
    put("+", &b[start..b.len() - end]);
    put(" ", &a[a.len() - end..(a.len() - end + 2).min(a.len())]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lists_grow_without_other_changes() -> Result<()> {
        let add = |old: &str| add(old, "allow_hosts", "b.org");
        for (old, new) in [
            ("", "allow_hosts = [\"b.org\"]\n"),
            ("[logs]\n", "allow_hosts = [\"b.org\"]\n\n[logs]\n"),
            (
                "# mine\nmax_agents = 2 # two\n\n[logs]\nclaude = [\"/x\"]\n",
                "# mine\nmax_agents = 2 # two\n\nallow_hosts = [\"b.org\"]\n\n[logs]\nclaude = [\"/x\"]\n",
            ),
            ("x = 1", "x = 1\nallow_hosts = [\"b.org\"]\n"),
            (
                "providers = [\n  \"exa\",\n]\n[a]\n",
                "providers = [\n  \"exa\",\n]\nallow_hosts = [\"b.org\"]\n\n[a]\n",
            ),
            ("allow_hosts = []\n", "allow_hosts = [\"b.org\"]\n"),
            (
                "providers = [\"x\"]\nallow_hosts = [\"a.org\"] # ]\n",
                "providers = [\"x\"]\nallow_hosts = [\"a.org\", \"b.org\"] # ]\n",
            ),
            (
                "allow_hosts = [\n    \"a.org\", # [one]\n    \"c.org\",\n]\n",
                "allow_hosts = [\n    \"a.org\", # [one]\n    \"c.org\",\n    \"b.org\",\n]\n",
            ),
            (
                "allow_hosts = [\n    \"a.org\"\n]\n",
                "allow_hosts = [\n    \"a.org\", \"b.org\"\n]\n",
            ),
        ] {
            assert_eq!(add(old)?.as_deref(), Some(new), "{old}");
        }
        assert_eq!(add("allow_hosts = [\"b.org\"]")?, None);
        // A comment at the end would hide the entry.
        assert!(add("allow_hosts = [\"a.org\" # last\n]\n").is_err());
        assert!(add("allow_hosts = \"a\"").is_err());
        assert_eq!(
            diff("a\nb\nc\nd\n", "a\nb\nx\nc\nd\n"),
            "@@ line 3 @@\n a\n b\n+x\n c\n d\n"
        );
        Ok(())
    }
    #[test]
    fn secrets_stay_closed() -> Result<()> {
        let t = tempfile::tempdir()?;
        let home = t.path().canonicalize()?;
        let own = home.join(".local/share/agenthub");
        for dir in [
            ".ssh",
            "Library/Keychains",
            "work/sub",
            ".local/share/agenthub",
        ] {
            std::fs::create_dir_all(home.join(dir))?;
        }
        for bad in [
            home.clone(),
            home.parent().unwrap().into(),
            "/".into(),
            home.join(".ssh"),
            home.join(".ssh/id"),
            home.join("Library"),
            home.join("Library/Keychains"),
            home.join(".local"),
            own.join("config.toml"),
        ] {
            assert!(refuse_secrets(&bad, &home, &own).is_err(), "{bad:?}");
        }
        refuse_secrets(&home.join("work/sub"), &home, &own)?;
        refuse_secrets(Path::new("/opt"), &home, &own)
    }
}
