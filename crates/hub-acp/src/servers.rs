//! The MCP servers that the user gave to a harness, and what the sandbox means for
//! them. Reads names, programs and addresses. Arguments, headers and variables can
//! hold secrets and are never reported.
use crate::accounts::{folder, home, read};
use hub_schema::{Config, HarnessKind};
use serde_json::Value;
use std::{
    env,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A program that the harness starts, inside the sandbox too.
    Program(String),
    Remote,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub name: String,
    pub kind: Kind,
    /// Its own folder in the home directory, if the sandbox closes that.
    pub closed: Option<PathBuf>,
    pub missing: bool,
}

/// JSON as OpenCode reads it: with comments and trailing commas.
fn relaxed(text: &str) -> Option<Value> {
    let mut out = String::with_capacity(text.len());
    let (mut chars, mut quoted) = (text.chars().peekable(), false);
    while let Some(c) = chars.next() {
        match (quoted, c, chars.peek()) {
            (true, '\\', _) => {
                out.push(c);
                out.extend(chars.next());
                continue;
            }
            (_, '"', _) => quoted = !quoted,
            (false, '/', Some('/')) => {
                while chars.next_if(|c| *c != '\n').is_some() {}
                continue;
            }
            (false, '/', Some('*')) => {
                let mut last = ' ';
                chars.next();
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
                continue;
            }
            (false, '}' | ']', _) => {
                let kept = out.trim_end().len();
                if out[..kept].ends_with(',') {
                    out.truncate(kept - 1);
                }
            }
            _ => {}
        }
        out.push(c);
    }
    serde_json::from_str(&out).ok()
}
/// The servers in the settings of a harness, as they are written there.
fn declared(kind: HarnessKind, project: &Path) -> Vec<(String, Value)> {
    let mut found: Vec<Value> = vec![];
    let load = |path: PathBuf| read(&path).and_then(|text| relaxed(&text));
    match kind {
        HarnessKind::ClaudeCode => {
            let dir = env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty());
            let file = dir.map_or_else(home, PathBuf::from).join(".claude.json");
            if let Some(v) = load(file) {
                found.push(v["mcpServers"].clone());
                let own = project
                    .to_str()
                    .map(|p| v["projects"][p]["mcpServers"].clone());
                found.extend(own);
            }
            found.extend(load(project.join(".mcp.json")).map(|v| v["mcpServers"].clone()));
        }
        HarnessKind::Codex => {
            for dir in [folder("CODEX_HOME", ".codex"), project.join(".codex")] {
                let table = read(&dir.join("config.toml"))
                    .and_then(|text| text.parse::<toml::Table>().ok())
                    .and_then(|mut t| t.remove("mcp_servers"));
                found.extend(table.and_then(|t| serde_json::to_value(t).ok()));
            }
        }
        HarnessKind::OpenCode => {
            let own = folder("XDG_CONFIG_HOME", ".config").join("opencode");
            for dir in [own, project.into(), project.join(".opencode")] {
                for name in ["opencode.json", "opencode.jsonc"] {
                    found.extend(load(dir.join(name)).map(|v| v["mcp"].clone()));
                }
            }
        }
        HarnessKind::GeminiCli => {
            let own = folder("GEMINI_CLI_HOME", "").join(".gemini");
            for file in [
                own.join("settings.json"),
                own.join("config/mcp_config.json"),
                project.join(".gemini/settings.json"),
            ] {
                found.extend(load(file).map(|v| v["mcpServers"].clone()));
            }
        }
    }
    let mut all: Vec<(String, Value)> = vec![];
    for (name, v) in found
        .into_iter()
        .filter_map(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .flatten()
    {
        // The last definition counts.
        all.retain(|(old, _)| *old != name);
        all.push((name, v));
    }
    all
}
/// Whether a path is open to agents by a setting of the user.
fn open(cfg: &Config, harness: &str, path: &Path) -> bool {
    let expand = |text: &str| match text.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => text.into(),
    };
    let preset = cfg.presets.get(harness);
    cfg.harness_read
        .iter()
        .chain(&cfg.harness_write)
        .chain(&cfg.add_dirs)
        .filter_map(|p| p.to_str())
        .chain(preset.iter().flat_map(|p| p.read.iter().chain(&p.write)).map(String::as_str))
        .any(|p| path.starts_with(expand(p)))
        // Closed on purpose, so there is nothing to explain.
        || preset.iter().flat_map(|p| &p.deny).any(|p| path.starts_with(expand(p)))
}
fn locate(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        let path = match program.strip_prefix("~/") {
            Some(rest) => home().join(rest),
            None => program.into(),
        };
        return path.is_file().then_some(path);
    }
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}
/// The folder where a program keeps its settings or login, by the usual names.
fn own_folder(name: &str, program: Option<&Path>) -> Option<PathBuf> {
    let home = home();
    let hidden = program.and_then(|path| {
        let first = path.strip_prefix(&home).ok()?.components().next()?;
        let first = first.as_os_str().to_str()?;
        let shared = [
            ".local", ".cargo", ".bun", ".npm", ".nvm", ".volta", ".deno",
        ];
        (first.starts_with('.') && !shared.contains(&first)).then(|| home.join(first))
    });
    let stem = program.and_then(|p| p.file_stem()?.to_str());
    let usual = [Some(name), stem].into_iter().flatten().flat_map(|name| {
        [
            home.join(format!(".{name}")),
            home.join(".config").join(name),
            home.join("Library/Application Support").join(name),
        ]
    });
    hidden.into_iter().chain(usual).find(|dir| dir.is_dir())
}
/// The servers of a harness, without agenthub itself.
pub fn configured(cfg: &Config, harness: &str, kind: HarnessKind, project: &Path) -> Vec<Server> {
    let mut all = vec![];
    for (name, v) in declared(kind, project) {
        let off = v["enabled"] == false || v["disabled"] == true;
        if off || name == "agenthub" || !v.is_object() {
            continue;
        }
        let command = v["command"].as_str().or_else(|| v["command"][0].as_str());
        let Some(command) = command else {
            all.push(Server {
                name,
                kind: Kind::Remote,
                closed: None,
                missing: false,
            });
            continue;
        };
        let program = locate(command);
        // Names of launchers say nothing about the server that they start.
        let launcher = [
            "npx", "bunx", "uvx", "uv", "node", "python3", "python", "deno", "sh",
        ];
        let base = Path::new(command).file_name().and_then(|n| n.to_str());
        let base = base.unwrap_or_default().to_owned();
        let known = program
            .as_deref()
            .filter(|_| !launcher.contains(&base.as_str()));
        let closed = own_folder(&name, known).filter(|dir| !open(cfg, harness, dir));
        all.push(Server {
            name,
            kind: Kind::Program(base),
            closed,
            missing: program.is_none(),
        });
    }
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all
}
/// A path as people write it, for messages.
pub fn short(path: &Path) -> String {
    match path.strip_prefix(home()) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}
/// How to open the folder of a server, once and for good.
pub fn advice(dir: &Path) -> String {
    let dir = short(dir);
    format!("Use --allow-read {dir}, or harness_read = [\"{dir}\"] in config.toml")
}
/// What the user should know when an agent starts.
pub(crate) fn notes(cfg: &Config, harness: &str, kind: HarnessKind, project: &Path) -> Vec<String> {
    configured(cfg, harness, kind, project)
        .into_iter()
        .filter_map(|s| {
            let dir = s.closed?;
            Some(format!(
                "the MCP server {} cannot read {} in the sandbox and may ask for a login. {}",
                s.name,
                short(&dir),
                advice(&dir)
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn comments_and_trailing_commas() {
        let v = relaxed("{ // one\n \"a\": \"x // \\\" y\", /* two, */ \"b\": [1, 2, ],\n}");
        assert_eq!(v.unwrap(), serde_json::json!({"a":"x // \" y","b":[1,2]}));
        assert!(relaxed("{").is_none());
    }
    #[test]
    fn servers_are_found_without_their_secrets() -> anyhow::Result<()> {
        let t = tempfile::tempdir()?;
        fs::write(
            t.path().join(".mcp.json"),
            r#"{"mcpServers":{
                "far":{"type":"http","url":"https://hidden.example.org","headers":{"a":"hidden"}},
                "near":{"command":"/nowhere/near","args":["hidden"],"env":{"K":"hidden"}},
                "agenthub":{"command":"hub","args":["mcp"]}}}"#,
        )?;
        let all = configured(
            &Config::default(),
            "claude",
            HarnessKind::ClaudeCode,
            t.path(),
        );
        let of = |name: &str| all.iter().find(|s| s.name == name).cloned();
        assert_eq!(of("far").unwrap().kind, Kind::Remote);
        assert_eq!(of("near").unwrap().kind, Kind::Program("near".into()));
        assert!(of("near").unwrap().missing);
        assert!(of("agenthub").is_none());
        assert!(!format!("{all:?}").contains("hidden"));
        Ok(())
    }
}
