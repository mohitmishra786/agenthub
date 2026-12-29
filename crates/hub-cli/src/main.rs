//! Command-line entry point for the agenthub.

mod doctor;
mod gc;
mod init;

#[path = "../../../benches/suite.rs"]
mod suite;
use clap::{Parser, Subcommand, ValueEnum};
use hub_hook::Scope;
use hub_schema::Config;
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    Plain,
    GeminiJson,
}

#[derive(Debug, Parser)]
#[command(
    name = "hub",
    version,
    about = "Local agent telemetry and sessions. Defaults to the interactive ACP shell."
)]
struct Cli {
    /// Use a disposable workspace for each leased workload.
    #[arg(long = "clone", global = true)]
    clone_workspace: bool,
    /// Run in an OCI image through memcage and msb.
    #[arg(long, global = true, value_name = "IMAGE")]
    sandbox: Option<String>,
    /// Grant networking to the harness or guest.
    #[arg(long,global=true,value_parser=["deny","localhost","allow"])]
    net: Option<String>,
    /// Native Seatbelt profile.
    #[arg(long,global=true,value_parser=["workspace","build"])]
    profile: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum Command {
    /// Inspect local capabilities and storage without making changes.
    Doctor {
        /// Emit a versioned report with check statuses and remediation.
        #[arg(long)]
        json: bool,
    },
    /// Print snippets by default, or create them in an explicit output directory.
    Init {
        /// Show the configuration without writing files (default).
        #[arg(long, conflicts_with = "write")]
        dry_run: bool,
        /// Exclusively create snippet files in DIR. Never edit live settings.
        #[arg(long, value_name = "DIR")]
        write: Option<std::path::PathBuf>,
    },
    /// Run the local telemetry receiver and log tailer.
    Daemon {
        /// Discard process output, including diagnostics, for unattended use.
        #[arg(long)]
        quiet: bool,
        #[arg(long)]
        prune: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        once: bool,
    },
    /// Handle a harness lifecycle event.
    Hook {
        event: String,
        /// Use gemini-json for SessionStart, AfterTool and SessionEnd in Gemini CLI.
        #[arg(long, value_enum, default_value = "plain")]
        format: Format,
        /// List the sessions of all projects at SessionStart.
        #[arg(long)]
        all_projects: bool,
    },
    /// Serve MCP over stdio.
    Mcp,
    /// Prepare a handoff capsule.
    Handoff {
        goal: String,
        #[arg(long, default_value = "manual")]
        session: String,
    },
    /// Open a wrapped native harness terminal.
    Attach {
        #[arg(long, required = true)]
        raw: bool,
        harness: Option<String>,
    },
    /// Show cross-harness statistics.
    Stats,
    /// Install a trusted local moli or chrome-headless-shell binary.
    Setup {
        name: String,
        binary: std::path::PathBuf,
    },
    /// Run the local 16 GB benchmark suite.
    Bench {
        #[arg(long)]
        mock: bool,
        #[arg(long)]
        urls: Option<std::path::PathBuf>,
        #[arg(long, hide = true)]
        mock_cdp: Option<u16>,
    },
    /// Stream scrubbed records as NDJSON.
    Export {
        #[arg(long)]
        include_blobs: bool,
    },
    /// Sweep orphan leases, scratch, shared caches and expired archive data.
    Gc {
        /// Move small archive files into the database. Requires exclusive access.
        #[arg(long)]
        pack: bool,
        /// Rebuild the archive database without unused pages, after packing if both
        /// are given. Requires exclusive access.
        #[arg(long)]
        vacuum: bool,
        #[arg(long)]
        days: Option<u32>,
        #[arg(long)]
        dry_run: bool,
    },
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?)
}
/// Hooks receive their event on a pipe. Nothing arrives on a terminal, where a
/// read would wait forever, or from an empty stream.
fn payload() -> anyhow::Result<Option<serde_json::Value>> {
    use std::io::{IsTerminal, Read};
    let mut stdin = std::io::stdin().lock();
    if stdin.is_terminal() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    stdin.read_to_end(&mut bytes)?;
    if bytes.trim_ascii().is_empty() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&bytes)?))
}
fn hook(event: &str, format: Format, scope: Scope) -> anyhow::Result<()> {
    let run = || -> anyhow::Result<String> {
        use anyhow::Context;
        let event = hub_hook::canonical(event).context("unknown lifecycle event")?;
        let (home, input) = if event == "SessionStart" {
            (Config::location()?, serde_json::Value::Null)
        } else {
            match payload()? {
                Some(input) => (Config::load()?.home, input),
                None if format == Format::GeminiJson => return Ok("{}".into()),
                None => return Ok(String::new()),
            }
        };
        let root = std::env::current_dir()?;
        match format {
            Format::GeminiJson => {
                Ok(hub_hook::gemini(&home, event, &input, &root, scope)?.to_string())
            }
            Format::Plain => hub_hook::plain(&home, event, &input, &root, scope),
        }
    };
    match run() {
        Ok(output) => print!("{output}"),
        Err(_) if format == Format::GeminiJson => {
            println!("{{}}");
            anyhow::bail!("Gemini hook failed. Check event, input JSON and local state.")
        }
        Err(e) => return Err(e),
    }
    Ok(())
}
/// Recognize the only read-only command with a sub-5 ms budget, in any spelling.
/// Anything unusual goes through clap, which gives the same result or an error.
fn startup_hook(mut args: impl Iterator<Item = String>) -> Option<(Format, Scope)> {
    if args.next()? != "hook" || hub_hook::canonical(&args.next()?) != Some("SessionStart") {
        return None;
    }
    let (mut format, mut scope) = (Format::Plain, Scope::Project);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--all-projects" if scope == Scope::Project => scope = Scope::All,
            "--format" if format == Format::Plain && args.next()? == "gemini-json" => {
                format = Format::GeminiJson
            }
            _ => return None,
        }
    }
    Some((format, scope))
}
fn main() -> anyhow::Result<()> {
    // Must stay first. Confined commands start through another copy of this program.
    hub_capsule::dispatch();
    // Skip clap, configuration, SQLite, and the async runtime on this path.
    if let Some((format, scope)) = startup_hook(
        std::env::args_os()
            .skip(1)
            .map_while(|a| a.into_string().ok()),
    ) {
        return hook("SessionStart", format, scope);
    }
    let cli = Cli::parse();
    let cmd = cli.command;
    if matches!(cmd, Some(Command::Daemon { quiet: true, .. })) {
        let sink = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
        rustix::stdio::dup2_stderr(&sink)?;
        rustix::stdio::dup2_stdout(&sink)?;
    }
    let workload = matches!(cmd, None | Some(Command::Attach { .. } | Command::Mcp));
    anyhow::ensure!(
        workload
            || (!cli.clone_workspace
                && cli.sandbox.is_none()
                && cli.net.is_none()
                && cli.profile.is_none()),
        "isolation options apply to the shell, attach or mcp"
    );
    anyhow::ensure!(
        cli.sandbox
            .as_deref()
            .is_none_or(|image| !image.trim().is_empty() && !image.starts_with('-')),
        "invalid sandbox image"
    );
    let configured = || -> anyhow::Result<Config> {
        let mut cfg = Config::load()?;
        cfg.clone_workspace = cli.clone_workspace;
        cfg.sandbox = cli.sandbox;
        if let Some(profile) = cli.profile {
            cfg.harness_profile = profile;
        }
        if let Some(net) = cli.net {
            if cfg.sandbox.is_some() {
                cfg.sandbox_network = net;
            } else {
                cfg.harness_network = Some(net);
            }
        }
        Ok(cfg)
    };
    if matches!(
        cmd,
        None | Some(Command::Daemon { .. } | Command::Attach { .. } | Command::Mcp)
    ) {
        // A nested stdio server is already inside its parent's lease and
        // has no right to open the authoritative lease database.
        if !matches!(cmd, Some(Command::Mcp)) || std::env::var_os("AGENTHUB_CONTROL").is_none() {
            hub_capsule::lease::recover(&Config::location()?)?;
        }
    }
    tracing::debug!(
        tools = hub_mcp::MEMORY_TOOLS.len(),
        hook_tokens = hub_hook::TOC_TOKENS,
        shell = hub_acp::SHELL_DESCRIPTION
    );
    match cmd {
        Some(Command::Doctor { json }) => doctor::run(json),
        Some(Command::Init { write, .. }) => init::run(write.as_deref())?,
        Some(Command::Hook {
            event,
            format,
            all_projects,
        }) => {
            let scope = if all_projects {
                Scope::All
            } else {
                Scope::Project
            };
            hook(&event, format, scope)?
        }
        Some(Command::Daemon {
            prune,
            dry_run,
            once,
            ..
        }) => {
            let mut cfg = Config::load()?;
            cfg.prune |= prune || dry_run;
            if once {
                return hub_ingest::tail::scan(&cfg, dry_run);
            }
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(hub_ingest::serve(cfg, dry_run))?;
        }
        Some(Command::Stats) => println!(
            "{}",
            serde_json::to_string_pretty(&hub_store::Store::open(&Config::load()?.home)?.stats()?)?
        ),
        Some(Command::Handoff { goal, session }) => println!(
            "{}",
            hub_capsule::snapshot(
                &hub_store::Store::open(&Config::load()?.home)?,
                &std::env::current_dir()?,
                &session,
                &goal,
                false
            )?
        ),
        Some(Command::Attach { harness, .. }) => {
            let cfg = configured()?;
            let _lock = hub_acp::delegate::exclusive(&cfg)?;
            runtime()?.block_on(hub_acp::raw(
                &cfg,
                hub_schema::HarnessKind::parse(harness.as_deref().unwrap_or(&cfg.harness))?,
            ))?;
        }
        Some(Command::Mcp) => runtime()?.block_on(hub_mcp::serve(configured()?))?,
        None => runtime()?.block_on(hub_acp::shell(configured()?))?,
        Some(Command::Setup { name, binary }) => hub_web::chrome::install(&name, &binary)?,
        Some(Command::Bench {
            mock,
            urls,
            mock_cdp,
        }) => {
            if let Some(port) = mock_cdp {
                return runtime()?.block_on(suite::mock::serve(port));
            }
            let report = runtime()?.block_on(suite::run(Config::load()?, mock, urls.as_deref()))?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Some(Command::Export { include_blobs }) => {
            hub_store::Store::open(&Config::load()?.home)?
                .export(std::io::stdout().lock(), include_blobs)?
        }
        Some(Command::Gc {
            days,
            dry_run,
            pack,
            vacuum,
        }) => {
            let plan = hub_store::Upkeep {
                days,
                dry: dry_run,
                pack,
                vacuum,
            };
            println!("{}", gc::run(plan)?);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_arguments_select_the_shell() {
        assert_eq!(Cli::try_parse_from(["hub"]).unwrap().command, None);
    }

    #[test]
    fn parses_each_subcommand() {
        for (name, expected) in [
            (
                "daemon",
                Command::Daemon {
                    prune: false,
                    dry_run: false,
                    once: false,
                    quiet: false,
                },
            ),
            ("mcp", Command::Mcp),
            ("stats", Command::Stats),
            (
                "bench",
                Command::Bench {
                    mock: false,
                    urls: None,
                    mock_cdp: None,
                },
            ),
        ] {
            assert_eq!(
                Cli::try_parse_from(["hub", name]).unwrap().command,
                Some(expected)
            );
        }
    }
}
