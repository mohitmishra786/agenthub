//! Generate reviewable snippets. No vendor configuration files are opened.
use anyhow::{Context, Result, ensure};
use rustix::fs::{AtFlags, Mode, OFlags, mkdirat, open, openat, statat};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::Write,
    path::{Component, Path},
};

struct Snippet {
    file: &'static str,
    target: &'static str,
    content: String,
}
fn hooks(gemini: bool) -> Value {
    let mut hooks = json!({});
    let flag = if gemini { " --format gemini-json" } else { "" };
    let tool = if gemini { "AfterTool" } else { "PostToolUse" };
    for name in ["SessionStart", tool, "SessionEnd"] {
        let mut group =
            json!({"hooks":[{"type":"command","command":format!("hub hook {name}{flag}")}]});
        if name == tool {
            group["matcher"] = json!(".*");
        }
        hooks[name] = json!([group]);
    }
    hooks
}
fn xml_path(path: &Path) -> Result<String> {
    let path = path.to_str().context("launchd needs UTF-8 paths")?;
    ensure!(
        Path::new(path).is_absolute() && !path.chars().any(char::is_control),
        "launchd needs absolute paths without control characters"
    );
    Ok(path
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;"))
}

fn launch_agent() -> Result<String> {
    let executable = xml_path(&std::env::current_exe()?)?;
    let home = std::env::var_os("HOME").context("HOME is required for launchd")?;
    let bin = xml_path(&Path::new(&home).join(".local/bin"))?;
    ensure!(!bin.contains(':'), "invalid PATH component");
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>agenthub.launchd</string>
    <key>ProgramArguments</key>
    <array><string>{executable}</string><string>daemon</string><string>--quiet</string></array>
    <key>ProcessType</key><string>Background</string>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>ThrottleInterval</key><integer>30</integer>
    <key>Umask</key><integer>63</integer>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key><string>{bin}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
    </dict>
</dict>
</plist>"#
    ))
}

fn snippets() -> Result<Vec<Snippet>> {
    let mcp = json!({"agenthub":{"command":"hub","args":["mcp"]}});
    let settings = json!({
        "hooks":hooks(false),
        "env":{"CLAUDE_CODE_ENABLE_TELEMETRY":"1","OTEL_EXPORTER_OTLP_ENDPOINT":"http://127.0.0.1:4318",
        "OTEL_EXPORTER_OTLP_PROTOCOL":"http/protobuf","OTEL_LOGS_EXPORTER":"otlp","OTEL_METRICS_EXPORTER":"otlp"}
    });
    let gemini = json!({
        "mcpServers":mcp,"hooks":hooks(true),
        "telemetry":{"enabled":true,"target":"local","otlpEndpoint":"http://127.0.0.1:4318","otlpProtocol":"http","logPrompts":false}
    });
    let opencode =
        json!({"mcp":{"agenthub":{"type":"local","command":["hub","mcp"],"enabled":true}}});
    let files = [
        Snippet{
            file:"agenthub.launchd.plist",
            target:"Optional macOS LaunchAgent (review before installing)",
            content:launch_agent()?,
        },
        Snippet {
            file: "claude-mcp.snippet.json",
            target: ".mcp.json (or run claude mcp add --scope project --transport stdio agenthub -- hub mcp)",
            content: serde_json::to_string_pretty(&json!({"mcpServers":mcp}))?,
        },
        Snippet {
            file: "claude-settings.snippet.json",
            target: ".claude/settings.json",
            content: serde_json::to_string_pretty(&settings)?,
        },
        Snippet {
            file: "codex.snippet.toml",
            target: "~/.codex/config.toml",
            content: r#"[mcp_servers.agenthub]
command = "hub"
args = ["mcp"]

[otel]
log_user_prompt = false
exporter = { otlp-http = { endpoint = "http://127.0.0.1:4318/v1/logs", protocol = "binary", headers = {} } }
metrics_exporter = { otlp-http = { endpoint = "http://127.0.0.1:4318/v1/metrics", protocol = "binary", headers = {} } }"#.into(),
        },
        Snippet {
            file: "gemini-settings.snippet.json",
            target: "~/.gemini/settings.json",
            content: serde_json::to_string_pretty(&gemini)?,
        },
        Snippet {
            file: "antigravity-mcp.snippet.json",
            target: "~/.gemini/config/mcp_config.json",
            content: serde_json::to_string_pretty(&json!({"mcpServers":mcp}))?,
        },
        Snippet {
            file: "agenthub-skills.snippet.toml",
            target: "config.toml of agenthub, only for more folders than ~/.agents/skills",
            content: r#"# Agents read these folders and never change them.
[skills]
enabled = true
read = ["~/team/skills"]

# Local MCP servers run inside the sandbox. Open the folder with their login:
# harness_read = ["~/.railway"]"#
                .into(),
        },
        Snippet {
            file: "opencode.snippet.json",
            target: "opencode.json",
            content: serde_json::to_string_pretty(&opencode)?,
        },
        Snippet {
            file: "opencode-plugin.snippet.txt",
            target: ".opencode/plugins/agenthub.ts",
            content: include_str!("opencode.ts.txt").trim_end().into(),
        },
    ];
    Ok(files.into())
}

fn write(dir: &Path, snippets: &[Snippet]) -> Result<()> {
    // Resolve each component relative to an open directory. Neither parent
    // symlink swaps nor pre-existing output names can redirect these writes.
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY;
    let mut fd = open(
        if dir.is_absolute() { "/" } else { "." },
        flags,
        Mode::empty(),
    )?;
    let mut components = dir.components().peekable();
    ensure!(
        !dir.as_os_str().is_empty() && dir != Path::new("/"),
        "supply a safe output directory"
    );
    while let Some(c) = components.next() {
        let name = match c {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(s) => s,
            _ => anyhow::bail!("parent traversal is not allowed"),
        };
        if components.peek().is_none() {
            match mkdirat(&fd, name, Mode::RWXU) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                Err(e) => return Err(e.into()),
            }
        }
        fd = openat(&fd, name, flags, Mode::empty())
            .context("expected a real directory with no symlinks")?;
    }
    for s in snippets {
        ensure!(
            matches!(
                statat(&fd, s.file, AtFlags::SYMLINK_NOFOLLOW),
                Err(rustix::io::Errno::NOENT)
            ),
            "refusing to replace {}",
            s.file
        );
    }
    for s in snippets {
        let output = openat(
            &fd,
            s.file,
            OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::WRONLY | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        let mut file = File::from(output);
        writeln!(file, "{}", s.content)?;
        file.sync_all()?;
    }
    Ok(())
}

pub fn run(directory: Option<&Path>) -> Result<()> {
    let mut snippets = snippets()?;
    let configured = hub_schema::Config::inspect(hub_schema::Config::location()?)?.otlp_port;
    let default = hub_schema::Config::default().otlp_port;
    // A free port differs every time, so snippets cannot name it.
    let port = if configured == 0 { default } else { configured };
    for s in &mut snippets {
        let address = |port| format!("//{}/", hub_ingest::otlp_address(port));
        let bare = |port| format!("//{}\"", hub_ingest::otlp_address(port));
        s.content = s
            .content
            .replace(&address(default), &address(port))
            .replace(&bare(default), &bare(port));
    }
    if let Some(dir) = directory {
        write(dir, &snippets)?;
        println!(
            "Created snippets in {}. Review and merge them manually.",
            dir.display()
        );
    } else {
        println!("Dry run. Review and merge the snippets manually.");
    }
    println!(
        "Put hub on PATH and run hub daemon for OTLP at http://{}.",
        hub_ingest::otlp_address(port)
    );
    for s in snippets {
        println!("\n# {} → {}", s.file, s.target);
        if directory.is_none() {
            println!("{}", s.content);
        }
    }
    Ok(())
}
