//! Supervised ACP sessions. Typed SDK requests travel over leased stdio.
pub mod delegate;
use agent_client_protocol::{
    schema::ProtocolVersion,
    v1::schema::{
        ContentBlock, InitializeRequest, McpServer, McpServerStdio, NewSessionRequest,
        PromptRequest, TextContent,
    },
};
use anyhow::{Context, Result, ensure};
use hub_capsule::{
    Watch,
    lease::{Lease, Posix, Supervisor},
    read, snapshot,
};
use hub_redact::clean;
use hub_schema::{Config, HarnessKind};
use hub_store::Store;
use memcage_core::MemoryBudget;
use serde_json::{Value, json};
use std::{io::Write, path::Path, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdout, Command},
    time::timeout,
};
pub const SHELL_DESCRIPTION: &str = "interactive ACP shell";

fn spawn(cfg: &Config, name: &str, args: &[String]) -> Result<Lease> {
    let mut cmd = Command::new(args.first().context("empty harness command")?);
    cmd.args(&args[1..]).env_remove("AGENTHUB_CONTROL");
    if let Some(p) = &cfg.control {
        cmd.env("AGENTHUB_CONTROL", p);
    }
    if let Some(trace) = &cfg.traceparent {
        cmd.env("TRACEPARENT", trace);
    }
    Posix.spawn(
        &mut cmd,
        cfg,
        name,
        MemoryBudget {
            soft_limit_mb: cfg.harness_mb * 3 / 4,
            hard_limit_mb: cfg.harness_mb,
            idle_ttl_secs: cfg.harness_idle,
        },
    )
}
struct Agent {
    lease: Lease,
    lines: Lines<BufReader<ChildStdout>>,
    id: u64,
    session: String,
}
impl Agent {
    async fn write(&mut self, v: &Value) -> Result<()> {
        let input = self.lease.child.stdin.as_mut().context("closed stdin")?;
        input.write_all(format!("{v}\n").as_bytes()).await?;
        input.flush().await?;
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
                        json!({"result":{"outcome":{"outcome":"cancelled"}}})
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
        anyhow::bail!("agent disconnected")
    }
    async fn start(cfg: &Config, h: HarnessKind, args: &[String]) -> Result<Self> {
        let mut lease = spawn(cfg, h.name(), args)?;
        let lines =
            BufReader::new(lease.child.stdout.take().context("missing ACP output")?).lines();
        let mut a = Self {
            lease,
            lines,
            id: 0,
            session: String::new(),
        };
        a.rpc("initialize", InitializeRequest::new(ProtocolVersion::V1))
            .await?;
        let server =
            McpServerStdio::new("agenthub", std::env::current_exe()?).args(vec!["mcp".into()]);
        let req = NewSessionRequest::new(std::env::current_dir()?)
            .mcp_servers(vec![McpServer::Stdio(server)]);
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
fn native_args(h: HarnessKind) -> Vec<String> {
    let args: &[&str] = match h {
        HarnessKind::ClaudeCode => &["claude", "-p", "--output-format", "json"],
        HarnessKind::Codex => &["codex", "exec", "--json"],
        HarnessKind::GeminiCli => &["gemini", "--output-format", "json", "-p"],
        HarnessKind::OpenCode => &["opencode", "run", "--format", "json"],
    };
    args.iter().map(|v| v.to_string()).collect()
}
async fn native(cfg: &Config, h: HarnessKind, text: &str) -> Result<String> {
    let mut args = cfg
        .native
        .get(h.name())
        .cloned()
        .unwrap_or_else(|| native_args(h));
    args.push(text.into());
    let mut lease = spawn(cfg, h.name(), &args)?;
    lease.child.stdin.take();
    let mut lines = BufReader::new(lease.child.stdout.take().context("missing output")?).lines();
    let mut result = String::new();
    while let Some(line) = lines.next_line().await? {
        let v: Value = serde_json::from_str(&line)?;
        for key in ["/result", "/response", "/item/text", "/part/text", "/text"] {
            if let Some(s) = v.pointer(key).and_then(Value::as_str) {
                result.push_str(s);
                break;
            }
        }
    }
    let status = lease.child.wait().await?;
    lease.stop().await?;
    ensure!(status.success(), "{} exited with {status}", h.name());
    Ok(clean(&result))
}
pub struct Shell {
    pub cfg: Config,
    pub harness: HarnessKind,
    agent: Option<Agent>,
    goal: String,
    context: String,
}
impl Shell {
    pub fn new(cfg: Config, harness: HarnessKind) -> Self {
        Self {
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
        if self.agent.is_none() {
            let args =
                self.cfg
                    .acp
                    .get(self.harness.name())
                    .cloned()
                    .or_else(|| match self.harness {
                        HarnessKind::GeminiCli => Some(vec!["gemini".into(), "--acp".into()]),
                        HarnessKind::OpenCode => Some(vec!["opencode".into(), "acp".into()]),
                        _ => None,
                    });
            if let Some(args) = args {
                match Agent::start(&self.cfg, self.harness, &args).await {
                    Ok(a) => self.agent = Some(a),
                    Err(e) if !self.cfg.acp.contains_key(self.harness.name()) => {
                        eprintln!("ACP unavailable ({e}), using native CLI")
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let out = if let Some(a) = &mut self.agent {
            let r = a.prompt(&input).await?;
            self.context.clear();
            r
        } else {
            let r = native(&self.cfg, self.harness, &input).await?;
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
            root,
            self.agent
                .as_ref()
                .map(|a| a.session.as_str())
                .unwrap_or(self.harness.name()),
            &self.goal,
            partial,
        )?;
        if let Some(mut a) = self.agent.take() {
            a.lease.stop().await?;
        }
        self.goal.clear();
        Ok(id)
    }
    pub fn wake(&mut self, h: HarnessKind, id: &str) -> Result<()> {
        ensure!(self.agent.is_none(), "hibernate before switching");
        let capsule = read(&Store::open(&self.cfg.home)?, id)?;
        self.context = serde_json::to_string(&capsule)?;
        self.harness = h;
        Ok(())
    }
}
pub async fn shell(mut cfg: Config) -> Result<()> {
    let _guard = delegate::exclusive(&cfg)?;
    cfg.control = Some(cfg.home.join(format!("delegate-{}", uuid::Uuid::new_v4())));
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let _watch = Watch(tx);
    let h = HarnessKind::parse(&cfg.harness)?;
    interactive(Shell::new(cfg, h), rx).await
}
pub async fn interactive(
    mut sh: Shell,
    mut events: tokio::sync::mpsc::Receiver<Option<String>>,
) -> Result<()> {
    let root = std::env::current_dir()?;
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        eprint!("{}> ", sh.harness.name());
        std::io::stderr().flush()?;
        let line = tokio::select! {
            line=stdin.next_line()=>line?,
            _=tokio::signal::ctrl_c()=>None,
            _=term.recv()=>None,
            Some(id)=events.recv()=>{
                if id.is_some() && id.as_ref()!=sh.agent.as_ref().map(|a|&a.lease.handle.lease_id){continue}
                Some("/idle".into())
            },
            _=tokio::time::sleep(Duration::from_secs(sh.cfg.harness_idle)),if sh.agent.is_some()=>Some("/idle".into()),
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
                Some(n) => match HarnessKind::parse(n.trim()) {
                    Ok(h) => h,
                    Err(e) => {
                        eprintln!("{e}");
                        continue;
                    }
                },
                None => sh.harness,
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
                Err(e) => eprintln!("{e:#}"),
            }
        }
    }
    Ok(())
}
pub fn raw(h: HarnessKind) -> Result<()> {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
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
    let pair = native_pty_system().openpty(PtySize::default())?;
    let mut child = pair.slave.spawn_command(CommandBuilder::new(h.name()))?;
    drop(pair.slave);
    let mut output = pair.master.try_clone_reader()?;
    let mut input = pair.master.take_writer()?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin(), &mut input);
    });
    let res = std::io::copy(&mut output, &mut std::io::stdout());
    if res.is_err() {
        let _ = child.kill();
    }
    ensure!(child.wait()?.success(), "PTY child failed");
    res?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn typed_exchange_and_failed_switch() -> Result<()> {
        let t = tempfile::tempdir()?;
        let mut cfg = Config::open(t.path().into())?;
        cfg.acp.insert("codex".into(),vec!["sh".into(),"-c".into(),r#"
read -r init
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
read -r session
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"one"}}'
read -r prompt
echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"hello"}}}}'
echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
read -r wait
"#.into()]);
        let mut sh = Shell::new(cfg, HarnessKind::Codex);
        assert_eq!(sh.ask("hi").await?, "hello");
        assert!(sh.hibernate(t.path(), false).await.is_err());
        assert!(sh.agent.as_mut().unwrap().lease.child.try_wait()?.is_none());
        let id = sh.hibernate(t.path(), true).await?;
        sh.wake(HarnessKind::OpenCode, &id)?;
        assert!(sh.context.contains("hi"));
        assert!(sh.agent.is_none());
        Ok(())
    }
    #[tokio::test]
    async fn native_structured_fallback() -> Result<()> {
        let t = tempfile::tempdir()?;
        let mut cfg = Config::open(t.path().into())?;
        cfg.native.insert(
            "claude".into(),
            vec!["sh".into(), "-c".into(), r#"echo '{"result":"ok"}'"#.into()],
        );
        assert_eq!(
            Shell::new(cfg, HarnessKind::ClaudeCode)
                .ask("hello")
                .await?,
            "ok"
        );
        Ok(())
    }
}
