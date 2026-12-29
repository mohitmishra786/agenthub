//! The way from a confined agent to the hub. Its MCP server and hooks cannot open the
//! store, so they talk to the process that started the agent. A random token keeps
//! other agents out, and the limits of the agent are enforced on this side.
use anyhow::{Context, Result, ensure};
use hub_schema::Config;
use serde::{Deserialize, Serialize};
use std::{
    fs::Permissions,
    future::Future,
    io::{Read, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream as Socket},
    path::{Path, PathBuf},
    pin::Pin,
    sync::OnceLock,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

pub const VARIABLE: &str = "AGENTHUB_RELAY";
/// Agents have more than one server only when they run in parallel themselves.
const CONNECTIONS: usize = 32;

/// First message of a connection. The rest belongs to the service.
#[derive(Debug, Serialize, Deserialize)]
pub struct Call {
    token: String,
    pub cwd: PathBuf,
    pub service: Service,
}
#[derive(Debug, Serialize, Deserialize)]
pub enum Service {
    Mcp,
    /// The input of the hook follows until the end of the stream.
    Hook {
        event: String,
        gemini: bool,
        all_projects: bool,
    },
    /// What Claude Code tells its status line follows until the end of the stream.
    Status,
}
type Answer = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
/// Serves connections. The MCP server is in a crate that depends on this one.
pub static SERVER: OnceLock<fn(Config, Call, UnixStream) -> Answer> = OnceLock::new();

/// One end of the way, for the agents that know its address.
pub struct Relay {
    pub address: String,
    _dir: tempfile::TempDir,
    task: JoinHandle<()>,
}
impl Relay {
    /// Listens for the agent that starts with `cfg`.
    pub fn open(cfg: &Config) -> Result<Self> {
        let server = *SERVER.get().context("the relay has no server")?;
        // The path has to fit into a socket address, which $TMPDIR may exceed.
        let base = Path::new("/private/tmp");
        let base = if base.is_dir() {
            base
        } else {
            Path::new("/tmp")
        };
        sweep(base);
        let dir = tempfile::Builder::new()
            .prefix(&format!("ah-{}-", std::process::id()))
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(base)?;
        let path = dir.path().join("s");
        let listener = UnixListener::bind(&path)?;
        let token = uuid::Uuid::new_v4().simple().to_string();
        let address = format!("{token}@{}", path.display());
        let cfg = cfg.clone();
        let task = tokio::spawn(async move {
            let mut open = JoinSet::new();
            loop {
                tokio::select! {
                    connection = listener.accept(), if open.len() < CONNECTIONS => {
                        let Ok((stream, _)) = connection else { continue };
                        let (cfg, token) = (cfg.clone(), token.clone());
                        open.spawn(async move {
                            if let Ok((call, stream)) = greet(stream, &token).await {
                                let _ = server(cfg, call, stream).await;
                            }
                        });
                    }
                    Some(_) = open.join_next(), if !open.is_empty() => {}
                }
            }
        });
        Ok(Self {
            address,
            _dir: dir,
            task,
        })
    }
}
impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}
/// Removes what crashed programs left behind.
fn sweep(base: &Path) {
    for entry in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let owner = name
            .to_str()
            .and_then(|n| n.strip_prefix("ah-")?.split('-').next()?.parse().ok());
        if let Some(pid) = owner
            && nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
                == Err(nix::errno::Errno::ESRCH)
        {
            // Those of other users stay, because they cannot be removed.
            let _ = std::fs::remove_file(entry.path().join("s"));
            let _ = std::fs::remove_dir(entry.path());
        }
    }
}
async fn greet(mut stream: UnixStream, token: &str) -> Result<(Call, UnixStream)> {
    let call = timeout(Duration::from_secs(5), async {
        let size = stream.read_u32().await?;
        ensure!(size <= 16 * 1024, "oversized greeting");
        let mut bytes = vec![0; size as usize];
        stream.read_exact(&mut bytes).await?;
        Ok(serde_json::from_slice::<Call>(&bytes)?)
    })
    .await??;
    ensure!(
        hub_store::hash(call.token.as_bytes()) == hub_store::hash(token.as_bytes()),
        "invalid token"
    );
    Ok((call, stream))
}

/// Connects a program that runs inside an agent, if this is one.
pub fn connect(service: Service) -> Result<Option<Socket>> {
    let Some(address) = std::env::var_os(VARIABLE) else {
        return Ok(None);
    };
    let address = address.to_str().context("invalid AGENTHUB_RELAY")?;
    let (token, path) = address.split_once('@').context("invalid AGENTHUB_RELAY")?;
    let call = serde_json::to_vec(&Call {
        token: token.into(),
        cwd: std::env::current_dir()?,
        service,
    })?;
    let mut socket = Socket::connect(path)
        .context("the ah process that started this agent does not answer. Start the agent again")?;
    socket.write_all(&u32::try_from(call.len())?.to_be_bytes())?;
    socket.write_all(&call)?;
    Ok(Some(socket))
}
/// Connects standard input and output to the relay until either side is done.
pub fn splice(socket: Socket) -> Result<()> {
    let mut up = socket.try_clone()?;
    std::thread::spawn(move || {
        // Unbuffered, so that every message arrives at once.
        let _ = copy(&mut std::io::stdin(), &mut up);
        let _ = up.shutdown(std::net::Shutdown::Write);
    });
    copy(&mut &socket, &mut std::io::stdout())?;
    Ok(())
}
fn copy(from: &mut impl Read, to: &mut impl Write) -> std::io::Result<()> {
    let mut buffer = [0; 64 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                to.write_all(&buffer[..n])?;
                to.flush()?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}
