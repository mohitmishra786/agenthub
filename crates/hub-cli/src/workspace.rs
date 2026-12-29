//! What the workspace of `ah` needs from the command line.
use crate::{Cli, launch, skills, telemetry};
use anyhow::{Context, Result, ensure};
use hub_acp::accounts;
use hub_schema::{Config, Harness};
use hub_tui::{Host, Launch, Topic};
use std::{io::IsTerminal, path::PathBuf, sync::Arc};

struct Workspace {
    cfg: Config,
    name: &'static str,
    root: PathBuf,
    project: String,
    agents: Vec<(String, bool)>,
}

/// Whether there is a terminal to draw on. Otherwise the line shell reads its input.
pub fn possible() -> bool {
    std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
}
pub fn run(cfg: Config, name: &'static str) -> Result<()> {
    let root = std::env::current_dir()?;
    let project = hub_trace::project(&root);
    let title = project.file_name().unwrap_or(project.as_os_str());
    let host = Workspace {
        project: title.to_string_lossy().into_owned(),
        root,
        agents: accounts::available(&cfg),
        cfg,
        name,
    };
    let runtime = crate::runtime()?;
    let result = runtime.block_on(hub_tui::run(Arc::new(host)));
    if result.is_ok() {
        // A report that is still being read must not hold up the end. After an error,
        // agents may still run, and dropping the runtime waits for their end.
        runtime.shutdown_background();
    }
    result
}
impl Host for Workspace {
    fn config(&self) -> &Config {
        &self.cfg
    }
    fn project(&self) -> String {
        self.project.clone()
    }
    fn agents(&self) -> Vec<(String, bool)> {
        self.agents.clone()
    }
    fn launch(&self, mut words: Vec<String>, capsule: Option<&str>) -> Result<Launch> {
        let mut all = vec![self.name.to_owned()];
        // Unlike in a shell, there is no place before the name of the agent.
        let end = words.iter().position(|w| w == "--").unwrap_or(words.len());
        if let Some(n) = words[..end].iter().position(|w| w == "--clone") {
            all.push(words.remove(n));
        }
        all.extend(words);
        let (own, agent) = launch::split(all)?;
        let agent = agent.context("name an agent first")?;
        let cli = Cli::read(self.name, own).map_err(|e| {
            let text = e.to_string();
            let line = text.lines().next().unwrap_or_default();
            anyhow::anyhow!("{}", line.trim_start_matches("error: "))
        })?;
        cli.check()?;
        ensure!(cli.command.is_none(), "name an agent first");
        let mut cfg = self.cfg.clone();
        cli.apply(&mut cfg)?;
        let harness = Harness::resolve(&cfg, &agent.name)?;
        let mut args = agent.args;
        if let Some(id) = capsule.or(cli.capsule.as_deref()) {
            launch::handoff(&cfg, &harness, id, &mut args)?;
        }
        Ok(Launch { cfg, harness, args })
    }
    fn prompt(&self, capsule: &str) -> String {
        launch::handoff_prompt(capsule)
    }
    fn report(&self, topic: Topic) -> Result<String> {
        Ok(match topic {
            Topic::Telemetry => telemetry::text(&telemetry::report(
                &self.cfg,
                &telemetry::Filter {
                    days: 7,
                    harness: None,
                    auth: None,
                },
            )?),
            Topic::Auth => launch::accounts_text(&accounts::status(&self.cfg, &self.root, true)),
            Topic::Skills => skills::text(&hub_capsule::skills::list(&self.cfg, &self.root)?),
        })
    }
    fn prepare(&self) -> Result<()> {
        hub_capsule::lease::recover(&self.cfg.home)
    }
}
