//! Command-line entry point for the agenthub scaffold.

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "hub",
    version,
    about = "Agenthub scaffold. Defaults to the interactive ACP shell."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum Command {
    /// Run the local telemetry receiver and log tailer.
    Daemon,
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

fn main() {
    let entry = match Cli::parse().command {
        None => hub_acp::SHELL_DESCRIPTION,
        Some(Command::Daemon) => "daemon",
        Some(Command::Hook) => "hook",
        Some(Command::Mcp) => "MCP server",
        Some(Command::Handoff) => "handoff",
        Some(Command::Stats) => "stats",
        Some(Command::Bench) => "bench",
    };
    tracing::debug!(
        entry,
        otlp = %hub_ingest::OTLP_ADDR,
        toc_tokens = hub_hook::TOC_TOKENS,
        web_tools = hub_mcp::WEB_TOOLS.len(),
        "selected scaffold entry point"
    );
    eprintln!("hub: {entry} is a scaffold placeholder");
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
            ("daemon", Command::Daemon),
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
