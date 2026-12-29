//! Command-line entry point for the agenthub.

mod doctor;
mod gc;
mod handoff;
mod init;
mod launch;
mod sandbox;
mod skills;
mod statusline;
mod telemetry;
mod workspace;

#[path = "../../../benches/suite.rs"]
mod suite;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use hub_hook::Scope;
use hub_schema::Config;
use std::process::ExitCode;
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    Plain,
    GeminiJson,
}

#[derive(Debug, Parser)]
#[command(
    name = "hub",
    version,
    about = "Runs coding agents in a sandbox, with shared memory and local telemetry.",
    long_about = "Runs coding agents in a sandbox, with shared memory and local telemetry.\n\n\
        ah claude|codex|opencode|gemini [ARGS]  Run an agent, or one from [harnesses] in config.toml.\n\
        ah                                      Open several agents side by side.\n\n\
        Options of an agent follow its name. --auth, --profile, --max-budget-usd, --add-dir,\n\
        --allow-read, --net, --no-sandbox and --capsule belong to ah there too, up to `--`."
)]
struct Cli {
    /// Use a disposable workspace for each leased workload.
    #[arg(long = "clone", global = true)]
    clone_workspace: bool,
    /// Run in an OCI image through memcage and msb.
    #[arg(long, global = true, value_name = "IMAGE")]
    sandbox: Option<String>,
    /// Network of the agent (allow by default) or guest (deny by default). `allowlist`
    /// opens only the hosts that `ah sandbox status` shows.
    #[arg(long,global=true,value_parser=["deny","localhost","allowlist","allow"])]
    net: Option<String>,
    /// API account from [auth.profiles] in config.toml. `workspace` and `build` select
    /// a sandbox profile instead.
    #[arg(long, global = true)]
    profile: Option<String>,
    /// Pay with a subscription (default) or an API key.
    #[arg(long,global=true,value_parser=["subscription","api"])]
    auth: Option<String>,
    /// Spend cap of a one-shot run. Only Claude Code can enforce it.
    #[arg(long, global = true, value_name = "USD")]
    max_budget_usd: Option<f64>,
    /// Folder outside the project that the agent may change. Can be repeated.
    #[arg(long, global = true, value_name = "DIR")]
    add_dir: Vec<std::path::PathBuf>,
    /// File or folder outside the project that the agent may read. Can be repeated.
    #[arg(long, global = true, value_name = "PATH")]
    allow_read: Vec<std::path::PathBuf>,
    /// Run the agent without a sandbox.
    #[arg(long, global = true)]
    no_sandbox: bool,
    /// Handoff capsule that the agent continues from.
    #[arg(long, global = true, value_name = "ID")]
    capsule: Option<String>,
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
    /// Prompt one agent at a time in a plain line shell and /switch between them.
    Shell,
    /// Show which accounts the agents use.
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Show what the agents can reach, or open a path or host for them.
    Sandbox {
        #[command(subcommand)]
        command: sandbox::Sandbox,
    },
    /// Show the skills that the agents see.
    Skills {
        #[command(subcommand)]
        command: SkillsCommand,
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
    /// Compile what the next agent needs to know, without a model.
    #[command(long_about = handoff::ABOUT)]
    Handoff(handoff::Handoff),
    /// Print an archived record that a handoff names.
    ReadBlob {
        /// Its ID, or at least the first 12 characters.
        id: String,
    },
    /// List or delete handoff capsules.
    Capsule {
        #[command(subcommand)]
        command: CapsuleCommand,
    },
    /// Open a wrapped native harness terminal.
    Attach {
        #[arg(long, required = true)]
        raw: bool,
        harness: Option<String>,
    },
    /// Show cross-harness statistics.
    Stats,
    /// Summarize tools, tokens, caches, memory, hooks and delegations of the agents.
    Telemetry {
        #[arg(long, default_value_t = 7, value_name = "N")]
        days: u32,
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Manage the index of which sessions changed which files.
    Trace {
        #[command(subcommand)]
        command: TraceCommand,
    },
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

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum AuthCommand {
    /// Report the login and account of every agent, without keys or identities.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum SkillsCommand {
    /// List all skills with their folders, links and agents.
    List {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum CapsuleCommand {
    /// Show all capsules, the latest first.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Delete capsules by their IDs, or at least the first 6 characters of them.
    Delete {
        #[arg(required = true)]
        key: Vec<String>,
    },
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum TraceCommand {
    /// Read the logs of all agents again. This fills the index and `telemetry` and
    /// leaves archived records alone.
    Rebuild {
        /// Also include sessions of the last N days that are not in the archive.
        #[arg(long, value_name = "N")]
        days: Option<u32>,
    },
}

impl Cli {
    /// Reads the command line without the name of the program.
    fn read(name: &'static str, args: Vec<String>) -> Result<Self, clap::Error> {
        let command = Cli::command().name(name).bin_name(name);
        Cli::from_arg_matches(&command.try_get_matches_from(args)?)
    }
    /// Checks the values that clap cannot.
    fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.max_budget_usd.is_none_or(|v| v.is_finite() && v > 0.0),
            "--max-budget-usd has to be positive"
        );
        anyhow::ensure!(
            self.sandbox
                .as_deref()
                .is_none_or(|image| !image.trim().is_empty() && !image.starts_with('-')),
            "invalid sandbox image"
        );
        Ok(())
    }
    /// Adds the options for agents to the settings.
    fn apply(&self, cfg: &mut Config) -> anyhow::Result<()> {
        cfg.clone_workspace |= self.clone_workspace;
        cfg.unconfined |= self.no_sandbox;
        if self.sandbox.is_some() {
            cfg.sandbox.clone_from(&self.sandbox);
        }
        if let Some(mode) = &self.auth {
            cfg.choice.mode = Some(hub_schema::AuthMode::parse(mode)?);
        }
        if self.max_budget_usd.is_some() {
            cfg.choice.max_budget_usd = self.max_budget_usd;
        }
        match &self.profile {
            Some(name) if matches!(name.as_str(), "workspace" | "build") => {
                cfg.harness_profile.clone_from(name)
            }
            Some(name) => cfg.choice.profile = Some(name.clone()),
            None => {}
        }
        for dir in &self.add_dir {
            cfg.add_dirs.push(std::path::absolute(dir)?);
        }
        for path in &self.allow_read {
            cfg.harness_read.push(std::path::absolute(path)?);
        }
        if let Some(net) = &self.net {
            if cfg.sandbox.is_some() {
                anyhow::ensure!(
                    net != hub_schema::egress::MODE,
                    "a guest supports --net deny and --net allow"
                );
                cfg.sandbox_network.clone_from(net);
            } else {
                cfg.harness_network = Some(net.clone());
            }
        }
        Ok(())
    }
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
/// Sends the event of a confined agent to the process that started it.
fn relayed(event: &str, format: Format, scope: Scope) -> anyhow::Result<Option<String>> {
    use hub_acp::relay::{self, Service};
    use std::io::{IsTerminal, Read, Write};
    let service = Service::Hook {
        event: event.into(),
        gemini: format == Format::GeminiJson,
        all_projects: scope == Scope::All,
    };
    let Some(mut socket) = relay::connect(service)? else {
        return Ok(None);
    };
    if event != "SessionStart" && !std::io::stdin().is_terminal() {
        let mut input = vec![];
        std::io::stdin().lock().read_to_end(&mut input)?;
        socket.write_all(&input)?;
    }
    socket.shutdown(std::net::Shutdown::Write)?;
    let mut answer = String::new();
    socket.read_to_string(&mut answer)?;
    match answer.split_at_checked(1) {
        Some(("\0", text)) => Ok(Some(text.into())),
        Some((_, text)) => anyhow::bail!("{text}"),
        None => anyhow::bail!("the relay closed the connection"),
    }
}
fn hook(event: &str, format: Format, scope: Scope) -> anyhow::Result<()> {
    if std::env::var_os(hub_acp::checkpoint::VARIABLE).is_some() {
        // A summary of another session. Nothing in it is worth recording.
        if format == Format::GeminiJson {
            println!("{{}}");
        }
        return Ok(());
    }
    let run = || -> anyhow::Result<String> {
        use anyhow::Context;
        let event = hub_hook::canonical(event).context("unknown lifecycle event")?;
        if let Some(output) = relayed(event, format, scope)? {
            return Ok(output);
        }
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
fn main() -> anyhow::Result<ExitCode> {
    // Must stay first. Confined commands start through another copy of this program.
    hub_capsule::dispatch();
    // Skip clap, configuration, SQLite, and the async runtime on this path.
    if let Some((format, scope)) = startup_hook(
        std::env::args_os()
            .skip(1)
            .map_while(|a| a.into_string().ok()),
    ) {
        return hook("SessionStart", format, scope).map(|()| ExitCode::SUCCESS);
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == "statusline")
    {
        return statusline::run();
    }
    let _ = hub_acp::relay::SERVER.set(hub_mcp::relay);
    let _ = hub_ingest::AFTER.set(hub_handoff::shadows);
    let args = std::env::args_os()
        .map(|a| a.into_string())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| anyhow::anyhow!("arguments have to be UTF-8"))?;
    let name = match args.first().map(std::path::Path::new) {
        Some(path) if path.file_name() == Some("ah".as_ref()) => "ah",
        _ => "hub",
    };
    let (own, agent) = launch::split(args)?;
    let mut cli = Cli::read(name, own).unwrap_or_else(|e| e.exit());
    let cmd = cli.command.take();
    if matches!(cmd, Some(Command::Daemon { quiet: true, .. })) {
        let sink = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
        rustix::stdio::dup2_stderr(&sink)?;
        rustix::stdio::dup2_stdout(&sink)?;
    }
    let starts = matches!(cmd, None | Some(Command::Attach { .. } | Command::Shell));
    let workload = starts || matches!(cmd, Some(Command::Mcp));
    if starts {
        launch::outermost()?;
    }
    anyhow::ensure!(
        workload
            || (!cli.clone_workspace
                && cli.sandbox.is_none()
                && cli.net.is_none()
                && cli.profile.is_none()
                && (cli.auth.is_none() || matches!(cmd, Some(Command::Telemetry { .. })))
                && cli.max_budget_usd.is_none()
                && cli.add_dir.is_empty()
                && cli.allow_read.is_empty()
                && !cli.no_sandbox),
        "options for agents apply to the shell, an agent, attach or mcp"
    );
    anyhow::ensure!(
        cli.capsule.is_none() || agent.is_some(),
        "--capsule needs an agent, as in `ah codex --capsule ID`"
    );
    cli.check()?;
    let configured = || -> anyhow::Result<Config> {
        let mut cfg = Config::load()?;
        cli.apply(&mut cfg)?;
        if let Some(depth) = std::env::var_os("AGENTHUB_DELEGATE_DEPTH") {
            // A value that nobody can read stops delegation instead of allowing it.
            cfg.depth = depth
                .to_str()
                .and_then(|d| d.parse().ok())
                .unwrap_or(u32::MAX);
        }
        Ok(cfg)
    };
    if matches!(cmd, Some(Command::Mcp))
        && let Some(socket) = hub_acp::relay::connect(hub_acp::relay::Service::Mcp)?
    {
        hub_acp::relay::splice(socket)?;
        return Ok(ExitCode::SUCCESS);
    }
    let interactive = cmd.is_none() && agent.is_none() && workspace::possible();
    // The workspace does this after it has drawn its first frame.
    if !interactive && (workload || matches!(cmd, Some(Command::Daemon { .. }))) {
        hub_capsule::lease::recover(&Config::location()?)?;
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
                hub_ingest::tail::scan(&cfg, dry_run)?;
                return Ok(ExitCode::SUCCESS);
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
        Some(Command::Telemetry {
            days,
            harness,
            json,
        }) => {
            let cfg = Config::load()?;
            let auth = cli.auth.as_deref().map(hub_schema::AuthMode::parse);
            let report = telemetry::report(
                &cfg,
                &telemetry::Filter {
                    days,
                    harness,
                    auth: auth.transpose()?,
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", telemetry::text(&report));
            }
        }
        Some(Command::Trace {
            command: TraceCommand::Rebuild { days },
        }) => println!(
            "{}",
            serde_json::to_string_pretty(&hub_ingest::rebuild::run(&Config::load()?, days)?)?
        ),
        Some(Command::Handoff(plan)) => return handoff::run(plan),
        Some(Command::ReadBlob { id }) => {
            let db = hub_store::Store::open(&Config::load()?.home)?;
            let id = db.evidence(&id)?;
            println!("{}", String::from_utf8(db.get(&id)?)?);
        }
        Some(Command::Capsule { command }) => {
            let db = hub_store::Store::open(&Config::load()?.home)?;
            match command {
                CapsuleCommand::List { json } => {
                    let all = hub_capsule::list(&db)?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&all)?);
                    } else {
                        telemetry::capsules(&all);
                    }
                }
                CapsuleCommand::Delete { key } => {
                    for key in key {
                        println!("deleted {}", hub_capsule::delete(&db, &key)?);
                    }
                }
            }
        }
        Some(Command::Attach { harness, .. }) => {
            let cfg = configured()?;
            let agent = launch::Agent {
                name: harness.unwrap_or_else(|| cfg.harness.clone()),
                args: vec![],
            };
            return runtime()?.block_on(launch::run(&cfg, agent, None, true));
        }
        Some(Command::Auth {
            command: AuthCommand::Status { json },
        }) => launch::status(&Config::load()?, json)?,
        Some(Command::Skills {
            command: SkillsCommand::List { json },
        }) => skills::list(&Config::load()?, json)?,
        Some(Command::Sandbox { command }) => sandbox::run(command)?,
        Some(Command::Shell) => runtime()?.block_on(hub_acp::shell(configured()?))?,
        Some(Command::Mcp) => runtime()?.block_on(hub_mcp::serve(configured()?))?,
        None => {
            let cfg = configured()?;
            match agent {
                Some(agent) => {
                    let capsule = cli.capsule.as_deref();
                    return runtime()?.block_on(launch::run(&cfg, agent, capsule, false));
                }
                None if interactive => workspace::run(cfg, name)?,
                None => runtime()?.block_on(hub_acp::shell(cfg))?,
            }
        }
        Some(Command::Setup { name, binary }) => hub_web::chrome::install(&name, &binary)?,
        Some(Command::Bench {
            mock,
            urls,
            mock_cdp,
        }) => {
            if let Some(port) = mock_cdp {
                runtime()?.block_on(suite::mock::serve(port))?;
                return Ok(ExitCode::SUCCESS);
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
    Ok(ExitCode::SUCCESS)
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
