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
trace_exporter = { otlp-http = { endpoint = "http://127.0.0.1:4318/v1/traces", protocol = "binary", headers = {} } }"#.into(),
        },
        Snippet {
            file: "gemini-settings.snippet.json",
            target: "~/.gemini/settings.json",
            content: serde_json::to_string_pretty(&gemini)?,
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
    let snippets = snippets()?;
    if let Some(dir) = directory {
        write(dir, &snippets)?;
        println!(
            "Created snippets in {}. Review and merge them manually.",
            dir.display()
        );
    } else {
        println!("Dry run. Review and merge the snippets manually.");
    }
    println!("Put hub on PATH and run hub daemon for OTLP at http://127.0.0.1:4318.");
    for s in snippets {
        println!("\n# {} → {}", s.file, s.target);
        if directory.is_none() {
            println!("{}", s.content);
        }
    }
    Ok(())
}
