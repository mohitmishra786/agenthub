//! Command-line entry point for the agenthub scaffold.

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
    Hook,
    /// Serve MCP over stdio.
    Mcp,
    /// Prepare a handoff capsule.
    Handoff,
    /// Show cross-harness statistics.
    Stats,
    /// Run the local 16 GB benchmark suite.
    Bench,
}

fn main() -> anyhow::Result<()> {
    let cmd = Cli::parse().command;
    let mut cfg = hub_schema::Config::load()?;
    tracing::debug!(
        tools = hub_mcp::WEB_TOOLS.len(),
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
        _ => anyhow::bail!("command unavailable in recorder-only build"),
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
            ("hook", Command::Hook),
            ("mcp", Command::Mcp),
            ("handoff", Command::Handoff),
            ("stats", Command::Stats),
            ("bench", Command::Bench),
        ] {
            assert_eq!(
                Cli::try_parse_from(["hub", name]).unwrap().command,
                Some(expected)
            );
        }
    }
}
