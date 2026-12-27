//! Command-line entry point for the agenthub.

#[path = "../../../benches/suite.rs"]
mod suite;
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "hub",
    version,
    about = "Local agent telemetry and sessions. Defaults to the interactive ACP shell."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum Command {
    /// Run the local telemetry receiver and log tailer.
    Daemon {
        #[arg(long)]
        prune: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        once: bool,
    },
    /// Handle a harness lifecycle event.
    Hook { event: String },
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
    /// Remove expired records and unreferenced archive bodies.
    Gc {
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
fn main() -> anyhow::Result<()> {
    // The startup hook is the only read-only command with a sub-5 ms budget.
    // Skip clap, configuration, SQLite, and the async runtime on this exact path.
    if std::env::args_os().skip(1).eq(["hook", "SessionStart"]) {
        print!(
            "{}",
            hub_hook::session_start(&hub_schema::Config::location()?)?
        );
        return Ok(());
    }
    let cmd = Cli::parse().command;
    let mut cfg = hub_schema::Config::load()?;
    tracing::debug!(
        tools = hub_mcp::MEMORY_TOOLS.len(),
        hook_tokens = hub_hook::TOC_TOKENS,
        shell = hub_acp::SHELL_DESCRIPTION
    );
    match cmd {
        Some(Command::Daemon {
            prune,
            dry_run,
            once,
        }) => {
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
            serde_json::to_string_pretty(&hub_store::Store::open(&cfg.home)?.stats()?)?
        ),
        Some(Command::Hook { event }) => {
            let v = if event == "SessionStart" {
                serde_json::Value::Null
            } else {
                serde_json::from_reader(std::io::stdin())?
            };
            print!(
                "{}",
                hub_hook::handle(&cfg.home, &event, &v, &std::env::current_dir()?)?
            );
        }
        Some(Command::Handoff { goal, session }) => println!(
            "{}",
            hub_capsule::snapshot(
                &hub_store::Store::open(&cfg.home)?,
                &std::env::current_dir()?,
                &session,
                &goal,
                false
            )?
        ),
        Some(Command::Attach { harness, .. }) => {
            let _lock = hub_acp::delegate::exclusive(&cfg)?;
            hub_acp::raw(hub_schema::HarnessKind::parse(
                harness.as_deref().unwrap_or(&cfg.harness),
            )?)?;
        }
        Some(Command::Mcp) => runtime()?.block_on(hub_mcp::serve(cfg))?,
        None => runtime()?.block_on(hub_acp::shell(cfg))?,
        Some(Command::Setup { name, binary }) => hub_web::chrome::install(&name, &binary)?,
        Some(Command::Bench {
            mock,
            urls,
            mock_cdp,
        }) => {
            if let Some(port) = mock_cdp {
                return runtime()?.block_on(suite::mock::serve(port));
            }
            let report = runtime()?.block_on(suite::run(cfg, mock, urls.as_deref()))?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Some(Command::Export { include_blobs }) => {
            hub_store::Store::open(&cfg.home)?.export(std::io::stdout().lock(), include_blobs)?
        }
        Some(Command::Gc { days, dry_run }) => {
            let count =
                hub_store::Store::open(&cfg.home)?.gc(days.or(cfg.retention_days), dry_run)?;
            println!(
                "{}",
                serde_json::json!({"dry_run":dry_run,"expired_blobs":count})
            );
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
