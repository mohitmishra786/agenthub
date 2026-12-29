//! Supervised ACP sessions. Typed SDK requests travel over leased stdio.
pub mod accounts;
pub mod checkpoint;
pub mod delegate;
pub mod relay;
pub mod sense;
pub mod servers;
mod vendor;
use agent_client_protocol::{
    schema::ProtocolVersion,
    v1::schema::{
        ContentBlock, EnvVariable, InitializeRequest, McpServer, McpServerStdio, NewSessionRequest,
        PromptRequest, TextContent,
    },
};
use anyhow::{Context, Result, ensure};
use hub_capsule::{
    Retired, Watch,
    lease::{Ended, IDLE_WARNING, Job, Lease, Meter},
    preset::{self, Launch},
    read, snapshot,
};
use hub_redact::clean;
use hub_schema::{Config, Harness, HarnessKind};
use hub_store::Store;
use memcage_core::MemoryBudget;
use relay::Relay;
use serde_json::{Value, json};
use std::{io::Write, path::Path, process::Command, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    net::unix::pipe::Receiver,
    signal::unix::{SignalKind, signal},
    sync::mpsc,
    time::timeout,
};
use vendor::Purpose;
pub const SHELL_DESCRIPTION: &str = "interactive ACP shell";

/// `idle` is the time without CPU activity after which the agent hibernates, or
/// zero for one that is never idle. The relay has to live as long as the agent.
fn job(
    cfg: &Config,
    h: &Harness,
    args: Vec<String>,
    purpose: Purpose,
    watch: Watch,
    idle: u64,
) -> Result<(Job, Option<Relay>)> {
    prepare(cfg, h, args, purpose, Some(watch), idle, None)
}
/// `dir` is the folder that the agent starts in, if not the current one.
fn prepare(
    cfg: &Config,
    h: &Harness,
    args: Vec<String>,
    purpose: Purpose,
    watch: Option<Watch>,
    idle: u64,
    dir: Option<&Path>,
) -> Result<(Job, Option<Relay>)> {
    ensure!(!args.is_empty(), "empty harness command");
    let account = cfg.account(h, &cfg.choice)?;
    let start = vendor::start(cfg, h, &account, args, purpose)?;
    let mut cmd = Command::new(&start.args[0]);
    cmd.args(&start.args[1..]);
    let mut job = Job::new(
        cmd,
        &h.name,
        MemoryBudget::with_hard_limit(cfg.harness_mb, idle),
    )?;
    if let Some(dir) = dir {
        job.command.current_dir(dir);
        (job.workdir, job.project) = (dir.into(), dir.into());
    }
    let mut inner = cfg.clone();
    // The tools of the hub must not be a way around the limits of the agent.
    if !cfg.unconfined && cfg.sandbox.is_none() {
        let reach = preset::network(cfg, h)?;
        inner.reach = Some(reach.to_string());
        inner.hosts = (reach == preset::Reach::Listed).then(|| preset::hosts(cfg, h, &account));
    }
    inner.harness.clone_from(&h.name);
    inner.account = Some((account.mode, account.profile.clone()));
    // A guest has no access to sockets of the host.
    let relay = match cfg.sandbox {
        // A checkpoint only writes text.
        None if purpose != Purpose::Checkpoint => Some(Relay::open(&inner)?),
        _ => None,
    };
    let launch = Launch {
        harness: h,
        account: &account,
        relay: relay.as_ref().map(|r| r.address.as_str()),
    };
    if !cfg.quiet {
        accounts::warn(
            cfg,
            h,
            account.mode,
            preset::keychain(cfg, &launch),
            &job.workdir,
        );
    }
    if let Some(kind) = h.kind
        && purpose == Purpose::Direct
        && !cfg.unconfined
        && cfg.sandbox.is_none()
    {
        let project = preset::project(&job.workdir)?;
        for text in servers::notes(cfg, &h.name, kind, &project) {
            hub_schema::notice(&format!("note: {text}"));
        }
    }
    job.harness(cfg, &launch)?;
    if cfg.sandbox.is_none() {
        job.command.envs(start.env);
        if let Some((name, text)) = &start.file {
            let path = job.private_file("settings.json", text)?;
            job.command.env(name, path);
        }
        if let Some(trace) = &cfg.traceparent {
            job.command.env("TRACEPARENT", trace);
        }
    }
    match watch {
        Some(watch) => {
            watch.root(job.workdir.clone());
            job.watch = Some(watch);
        }
        None => job.quiet = true,
    }
    Ok((job, relay))
}
struct Agent {
    watch: Watch,
    lease: Lease,
    _relay: Option<Relay>,
    /// Nobody can answer questions, and the sandbox limits what they are about.
    approve: bool,
    lines: Lines<BufReader<Receiver>>,
    id: u64,
    session: String,
}
impl Agent {
    async fn write(&mut self, v: &Value) -> Result<()> {
        let input = self.lease.stdin.as_mut().context("closed stdin")?;
        // The pipe breaks when the agent has ended.
        if input.write_all(format!("{v}\n").as_bytes()).await.is_err() {
            return Err(self.ended().await);
        }
        Ok(())
    }
    async fn rpc(
        &mut self,
        method: &str,
        params: impl serde::Serialize,
    ) -> Result<(Value, String)> {
        self.id += 1;
        self.write(&json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}))
            .await?;
        let mut answer = String::new();
        while let Some(line) = self.lines.next_line().await? {
            let msg: Value = serde_json::from_str(&line)?;
            if let Some(method) = msg["method"].as_str() {
                if !msg["id"].is_null() {
                    let mut reply = if method == "session/request_permission" {
                        let once = msg["params"]["options"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .find(|o| self.approve && o["kind"] == "allow_once");
                        match once {
                            Some(o) => {
                                json!({"result":{"outcome":{"outcome":"selected","optionId":o["optionId"]}}})
                            }
                            None => json!({"result":{"outcome":{"outcome":"cancelled"}}}),
                        }
                    } else {
                        json!({"error":{"code":-32601,"message":"unsupported client request"}})
                    };
                    reply["jsonrpc"] = json!("2.0");
                    reply["id"] = msg["id"].clone();
                    self.write(&reply).await?;
                } else if msg
                    .pointer("/params/update/sessionUpdate")
                    .and_then(Value::as_str)
                    == Some("agent_message_chunk")
                {
                    answer.push_str(
                        msg.pointer("/params/update/content/text")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    );
                }
            } else if msg["id"] == self.id {
                ensure!(
                    msg.get("error").is_none(),
                    "ACP request failed: {}",
                    clean(&msg["error"].to_string())
                );
                return Ok((msg["result"].clone(), clean(&answer)));
            }
        }
        Err(self.ended().await)
    }
    /// Why the agent stopped answering.
    async fn ended(&mut self) -> anyhow::Error {
        match timeout(Duration::from_secs(5), self.lease.wait()).await {
            Ok(Ok(ended)) => anyhow::anyhow!("{ended}"),
            Ok(Err(error)) => error,
            Err(_) => anyhow::anyhow!("the agent closed its output"),
        }
    }
    async fn start(cfg: &Config, h: &Harness, args: Vec<String>, watch: Watch) -> Result<Self> {
        let (job, relay) = job(
            cfg,
            h,
            args,
            Purpose::Protocol,
            watch.clone(),
            cfg.harness_idle,
        )?;
        let mut lease = job.piped(cfg)?;
        let lines = BufReader::new(lease.stdout.take().context("missing ACP output")?).lines();
        let mut a = Self {
            watch,
            lease,
            _relay: relay,
            approve: cfg.unattended && !cfg.unconfined,
            lines,
            id: 0,
            session: String::new(),
        };
        a.rpc("initialize", InitializeRequest::new(ProtocolVersion::V1))
            .await?;
        let server =
            McpServerStdio::new("agenthub", std::env::current_exe()?).args(vec!["mcp".into()]);
        // Not every agent passes its own environment on.
        let server = match &a._relay {
            Some(relay) => server.env(vec![EnvVariable::new(relay::VARIABLE, &*relay.address)]),
            None => server,
        };
        let mut req = NewSessionRequest::new(a.lease.workdir.clone());
        if cfg.sandbox.is_none() {
            req = req.mcp_servers(vec![McpServer::Stdio(server)]);
        }
        let (res, _) = a.rpc("session/new", req).await?;
        a.session = res["sessionId"]
            .as_str()
            .context("agent did not return a session")?
            .into();
        Ok(a)
    }
    async fn prompt(&mut self, text: &str) -> Result<String> {
        let req = PromptRequest::new(
            self.session.clone(),
            vec![ContentBlock::Text(TextContent::new(text))],
        );
        Ok(self.rpc("session/prompt", req).await?.1)
    }
}
async fn native(cfg: &Config, h: &Harness, text: &str, watch: Watch) -> Result<String> {
    let mut args = vendor::prompt(cfg, h)?;
    args.push(text.into());
    let (job, _relay) = job(cfg, h, args, Purpose::Prompt, watch, 0)?;
    let mut lease = job.piped(cfg)?;
    lease.stdin.take();
    let mut output = vec![];
    // Enough for any answer, and a limit for an agent that never stops.
    let mut stdout = lease
        .stdout
        .take()
        .context("missing output")?
        .take(64 << 20);
    stdout.read_to_end(&mut output).await?;
    drop(stdout);
    let ended = lease.wait().await?;
    let answer = vendor::answer(&String::from_utf8_lossy(&output));
    if let Err(error) = ended.success() {
        // What the agent said is more useful than its status.
        return Err(match answer {
            Err(reason) => error.context(reason),
            Ok(_) if !ended.errors.is_empty() => {
                let last: Vec<_> = ended.errors.lines().rev().take(5).collect();
                let last: Vec<_> = last.into_iter().rev().collect();
                error.context(clean(&last.join("\n")))
            }
            Ok(_) => error,
        });
    }
    if cfg.clone_workspace {
        let id = snapshot(
            &Store::open(&cfg.home)?,
            &lease.workdir,
            &h.name,
            text,
            true,
        )?;
        hub_schema::notice(&format!("Clone capsule: {id}"));
    }
    Ok(clean(&answer?))
}
pub struct Shell {
    pub cfg: Config,
    pub harness: Harness,
    agent: Option<Agent>,
    goal: String,
    context: String,
    tx: mpsc::UnboundedSender<Retired>,
    events: mpsc::UnboundedReceiver<Retired>,
}
impl Shell {
    pub fn new(cfg: Config, harness: Harness) -> Self {
        let (tx, events) = mpsc::unbounded_channel();
        Self {
            tx,
            events,
            cfg,
            harness,
            agent: None,
            goal: String::new(),
            context: String::new(),
        }
    }
    pub async fn ask(&mut self, text: &str) -> Result<String> {
        timeout(Duration::from_secs(self.cfg.harness_idle), self.turn(text)).await?
    }
    async fn turn(&mut self, text: &str) -> Result<String> {
        self.goal = clean(text);
        let input = format!("{}\n{}", self.context, text);
        let watch = || {
            Watch::new(
                self.cfg.home.clone(),
                self.harness.name.clone(),
                self.goal.clone(),
                self.tx.clone(),
            )
        };
        if self.agent.is_none() {
            // Their server would use the background service, which is out of the reach
            // of the sandbox.
            let args = vendor::protocol(&self.cfg, &self.harness).filter(|_| {
                self.harness.kind != Some(HarnessKind::OpenCode)
                    || self.cfg.unconfined
                    || self.cfg.acp.contains_key(&self.harness.name)
            });
            if let Some(args) = args {
                match Agent::start(&self.cfg, &self.harness, args, watch()?).await {
                    Ok(a) => self.agent = Some(a),
                    Err(e)
                        if self.cfg.sandbox.is_none()
                            && !self.cfg.acp.contains_key(&self.harness.name) =>
                    {
                        hub_schema::notice(&format!("ACP unavailable ({e:#}), using native CLI"))
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let out = if let Some(a) = &mut self.agent {
            a.watch.context(
                a.lease.workdir.clone(),
                a.session.clone(),
                self.goal.clone(),
            );
            let answer = a.prompt(&input).await;
            a.watch.rest();
            if answer.is_err() && a.lease.finished() {
                // The next prompt starts a new one.
                self.agent = None;
            }
            let answer = answer?;
            self.context.clear();
            answer
        } else {
            let r = native(&self.cfg, &self.harness, &input, watch()?).await?;
            self.context = format!(
                "Previous request: {}\nResponse: {}",
                self.goal,
                r.chars().take(8192).collect::<String>()
            );
            r
        };
        Ok(out)
    }
    pub async fn hibernate(&mut self, root: &Path, partial: bool) -> Result<String> {
        let id = snapshot(
            &Store::open(&self.cfg.home)?,
            self.agent
                .as_ref()
                .filter(|_| self.cfg.clone_workspace)
                .map_or(root, |a| a.lease.workdir.as_path()),
            self.agent
                .as_ref()
                .map(|a| a.session.as_str())
                .unwrap_or(&self.harness.name),
            &self.goal,
            partial,
        )?;
        if let Some(mut a) = self.agent.take() {
            a.lease.stop().await?;
        }
        self.goal.clear();
        Ok(id)
    }
    pub fn wake(&mut self, h: Harness, id: &str) -> Result<()> {
        ensure!(self.agent.is_none(), "hibernate before switching");
        let capsule = read(&Store::open(&self.cfg.home)?, id)?;
        self.context = serde_json::to_string(&capsule)?;
        self.harness = h;
        Ok(())
    }
}
pub async fn shell(mut cfg: Config) -> Result<()> {
    cfg.control = Some(cfg.home.join(format!("delegate-{}", uuid::Uuid::new_v4())));
    let h = Harness::resolve(&cfg, &cfg.harness)?;
    interactive(Shell::new(cfg, h)).await
}
pub async fn interactive(mut sh: Shell) -> Result<()> {
    let root = std::env::current_dir()?;
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut term = signal(SignalKind::terminate())?;
    // memcage ends an agent that uses no CPU time. Some use a little all the time,
    // so an unused prompt ends them as well, shortly after memcage would have.
    let idle = Duration::from_secs(sh.cfg.harness_idle) + IDLE_WARNING;
    loop {
        eprint!("{}> ", sh.harness.name);
        std::io::stderr().flush()?;
        let line = tokio::select! {
            line=stdin.next_line()=>line?,
            _=tokio::signal::ctrl_c()=>None,
            _=term.recv()=>None,
            Some(retired)=sh.events.recv()=>{
                if let Some(a)=&sh.agent && a.lease.handle.lease_id!=retired.lease{continue}
                if let Some(mut a)=sh.agent.take(){a.lease.stop().await?;}
                eprintln!("{} hibernated because {}. Handoff capsule: {}",sh.harness.name,retired.reason,retired.capsule);
                sh.goal.clear();
                sh.wake(sh.harness.clone(),&retired.capsule)?;
                continue
            },
            _=tokio::time::sleep(idle),if sh.agent.is_some()=>Some("/idle".into()),
        };
        let Some(line) = line else {
            if sh.agent.is_some() || !sh.goal.is_empty() {
                sh.hibernate(&root, true).await?;
            }
            break;
        };
        if line == "/quit" {
            if sh.agent.is_some() || !sh.goal.is_empty() {
                sh.hibernate(&root, false).await?;
            }
            break;
        }
        if line.starts_with("/switch ") || line == "/idle" {
            let next = match line.strip_prefix("/switch ") {
                Some(n) => match Harness::resolve(&sh.cfg, n.trim()) {
                    Ok(h) => h,
                    Err(e) => {
                        eprintln!("{e}");
                        continue;
                    }
                },
                None => sh.harness.clone(),
            };
            match sh.hibernate(&root, false).await {
                Ok(id) => sh.wake(next, &id)?,
                Err(e) => eprintln!("hibernate failed: {e:#}"),
            }
        } else if !line.trim().is_empty() {
            let result = tokio::select! {
                result=sh.ask(&line)=>Some(result),
                _=tokio::signal::ctrl_c()=>None,
                _=term.recv()=>None,
            };
            let Some(result) = result else {
                sh.hibernate(&root, true).await?;
                break;
            };
            if let Some(path) = sh.cfg.control.clone()
                && path.try_exists()?
            {
                let request = serde_json::from_slice(&std::fs::read(&path)?)?;
                match delegate::resume(&mut sh, &root, &request).await {
                    Ok(report) => println!("{report}"),
                    Err(e) => eprintln!("delegation failed: {e:#}"),
                }
                std::fs::remove_file(path)?;
            }
            match result {
                Ok(out) => println!("{out}"),
                Err(e) if sh.cfg.sandbox.is_some() || sh.cfg.clone_workspace => return Err(e),
                Err(e) => eprintln!("{e:#}"),
            }
        }
    }
    Ok(())
}
/// Names the hosts that the allowlist refused. An error names them itself.
fn refused(name: &str, ended: &Result<Option<Ended>>) {
    if let Ok(Some(ended)) = ended
        && ended.success().is_ok()
        && let Some(text) = &ended.refused
    {
        hub_schema::notice(&format!("{name}: {text}"));
    }
}
/// Runs the command line of a harness with the user's own arguments.
pub async fn launch(
    cfg: &Config,
    h: &Harness,
    args: Vec<String>,
    terminal: bool,
) -> Result<Option<Ended>> {
    let mut all = vendor::program(cfg, h)?;
    all.extend(args);
    let (tx, _rx) = mpsc::unbounded_channel();
    let watch = Watch::new(cfg.home.clone(), h.name.clone(), "raw terminal".into(), tx)?;
    // Someone may be reading the screen, so there is no idle limit.
    let (job, _relay) = job(cfg, h, all, Purpose::Direct, watch, 0)?;
    if !terminal {
        let ended = on_pipes(cfg, job).await;
        refused(&h.name, &ended);
        return ended;
    }
    let news = std::sync::Arc::new(std::sync::Mutex::new(None));
    let tell = news.clone();
    let watched = sense::Watched {
        cfg: cfg.clone(),
        harness: h.clone(),
        workdir: job.workdir.clone(),
        since: hub_schema::now(),
        meter: job.meter.clone(),
    };
    let watcher = sense::watch(watched, move |sensed| {
        if let sense::Sensed::Stopped(Some(path)) = sensed {
            *tell.lock().unwrap() = Some(path);
        }
    });
    let ended = on_terminal(cfg, job).await;
    watcher.abort();
    // The screen belonged to the agent until now.
    refused(&h.name, &ended);
    if let Some(path) = news.lock().unwrap().take() {
        hub_schema::notice(&format!(
            "{} reached its limit. The handoff is in {}\n`ah handoff --to HARNESS` continues the work elsewhere",
            h.name,
            path.display()
        ));
    }
    ended
}
/// An agent on a terminal that somebody else draws.
pub struct Attached {
    pub lease: Lease,
    /// The other end of the terminal. It has to be read until the agent has ended.
    pub screen: std::os::fd::OwnedFd,
    pub meter: std::sync::Arc<Meter>,
    /// Its tools and hooks need it until the agent has ended.
    pub relay: Option<Relay>,
}
/// Starts the command line of a harness on a new terminal. It needs the runtime for the
/// relay, and may block for a moment. `None` removes a variable.
pub fn attach(
    cfg: &Config,
    h: &Harness,
    args: Vec<String>,
    size: rustix::termios::Winsize,
    env: &[(&str, Option<&str>)],
) -> Result<Attached> {
    let mut all = vendor::program(cfg, h)?;
    all.extend(args);
    let (tx, _rx) = mpsc::unbounded_channel();
    let watch = Watch::new(cfg.home.clone(), h.name.clone(), "raw terminal".into(), tx)?;
    let (mut job, relay) = job(cfg, h, all, Purpose::Direct, watch, 0)?;
    for (name, value) in env {
        match value {
            Some(value) => job.command.env(name, value),
            None => job.command.env_remove(name),
        };
    }
    let meter = job.meter.clone();
    let pair = terminal_pair(size)?;
    Ok(Attached {
        lease: job.on_terminal(cfg, pair.slave)?,
        screen: pair.master,
        meter,
        relay,
    })
}
/// A new terminal that no other program inherits.
fn terminal_pair(size: rustix::termios::Winsize) -> Result<nix::pty::OpenptyResult> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    let pair = nix::pty::openpty(None, None)?;
    for fd in [&pair.master, &pair.slave] {
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    }
    rustix::termios::tcsetwinsize(&pair.master, size)?;
    Ok(pair)
}
/// Waits for the agent, or ends it when the hub is told to stop.
struct Signals([tokio::signal::unix::Signal; 3]);
impl Signals {
    fn new() -> Result<Self> {
        Ok(Self([
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
            signal(SignalKind::hangup())?,
        ]))
    }
    async fn recv(&mut self) {
        let [a, b, c] = &mut self.0;
        tokio::select! { _=a.recv()=>{}, _=b.recv()=>{}, _=c.recv()=>{} }
    }
}
async fn on_pipes(cfg: &Config, job: Job) -> Result<Option<Ended>> {
    use std::io::{IsTerminal, Read};
    let mut signals = Signals::new()?;
    let mut lease = job.piped(cfg)?;
    let mut stdout = lease.stdout.take().context("missing output")?;
    if let Some(mut input) = lease
        .stdin
        .take()
        .filter(|_| !std::io::stdin().is_terminal())
    {
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(4);
        // Reading may never end, so no part of the runtime can wait for it.
        std::thread::spawn(move || {
            let mut buffer = [0; 64 * 1024];
            while let Ok(n @ 1..) = std::io::stdin().read(&mut buffer) {
                if tx.blocking_send(buffer[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            while let Some(bytes) = rx.recv().await {
                if input.write_all(&bytes).await.is_err() {
                    break;
                }
            }
        });
    }
    let drain = tokio::spawn(async move {
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(n @ 1..) = stdout.read(&mut buffer).await {
            let mut out = std::io::stdout().lock();
            if out
                .write_all(&buffer[..n])
                .and_then(|()| out.flush())
                .is_err()
            {
                break;
            }
        }
    });
    let ended = tokio::select! {
        ended=lease.wait()=>Some(ended?),
        _=signals.recv()=>None,
    };
    lease.stop().await?;
    drain.await?;
    Ok(ended)
}
async fn on_terminal(cfg: &Config, job: Job) -> Result<Option<Ended>> {
    use std::io::IsTerminal;
    struct Restore(String);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::process::Command::new("stty").arg(&self.0).status();
        }
    }
    let _restore = if std::io::stdin().is_terminal() {
        let state = std::process::Command::new("stty")
            .stdin(std::process::Stdio::inherit())
            .arg("-g")
            .output()?;
        ensure!(state.status.success(), "cannot save terminal mode");
        let old = Restore(String::from_utf8(state.stdout)?.trim().into());
        ensure!(
            std::process::Command::new("stty")
                .args(["raw", "-echo"])
                .status()?
                .success(),
            "cannot set raw mode"
        );
        Some(old)
    } else {
        None
    };
    // Before the first size is read, so that no change is missed.
    let mut resize = signal(SignalKind::window_change())?;
    let mut signals = Signals::new()?;
    let pair = terminal_pair(terminal_size())?;
    let screen = pair.master.try_clone()?;
    let mut output = std::fs::File::from(pair.master);
    let mut input = output.try_clone()?;
    let mut lease = job.on_terminal(cfg, pair.slave)?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin(), &mut input);
    });
    let drain = tokio::task::spawn_blocking(move || show(&mut output));
    let ended = loop {
        tokio::select! {
            ended=lease.wait()=>break Some(ended?),
            _=resize.recv()=>rustix::termios::tcsetwinsize(&screen, terminal_size())?,
            _=signals.recv()=>break None,
        }
    };
    lease.stop().await?;
    // The last output often explains a failure.
    drain.await??;
    Ok(ended)
}
/// Copies terminal output as it arrives. A prompt does not end with a newline.
fn show(output: &mut impl std::io::Read) -> std::io::Result<()> {
    let mut screen = std::io::stdout().lock();
    let mut buffer = [0; 16 * 1024];
    loop {
        match output.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                screen.write_all(&buffer[..n])?;
                screen.flush()?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            // Every process has let go of the terminal.
            Err(e) if e.raw_os_error() == Some(nix::libc::EIO) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}
/// Size of the terminal of the hub, or a common one when there is none.
pub fn terminal_size() -> rustix::termios::Winsize {
    let sizes = [
        rustix::termios::tcgetwinsize(std::io::stdout()),
        rustix::termios::tcgetwinsize(std::io::stdin()),
    ];
    sizes
        .into_iter()
        .flatten()
        .find(|size| size.ws_row > 0 && size.ws_col > 0)
        .unwrap_or(rustix::termios::Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        })
}
