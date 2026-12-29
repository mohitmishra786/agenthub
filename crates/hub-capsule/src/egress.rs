//! The only way out for an agent with `--net allowlist`: a proxy on a local port. The
//! sandbox denies everything else, so a program that ignores the proxy reaches nothing.
//! Names are looked up here and never by the agent. TLS stays end to end.
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hub_schema::{
    Config, cache_append,
    egress::{normal, permits, reachable, split},
    now,
};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream, lookup_host},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

const HEAD: usize = 32 * 1024;
const CONNECTIONS: usize = 256;
/// Hosts that one agent can add to the log.
const NAMES: usize = 200;
const LOG_BYTES: u64 = 256 * 1024;
/// Updates and statistics, which agents do without. Only the log names them.
const EXTRAS: &[&str] = &[
    "downloads.claude.ai:443",
    "http-intake.logs.us5.datadoghq.com:443",
    "lh3.googleusercontent.com:443",
    "play.googleapis.com:443",
];
const PATIENCE: Duration = Duration::from_secs(10);

/// What the proxy did not let through, one JSON object per line.
pub fn log(cfg: &Config) -> PathBuf {
    cfg.home.join("logs/egress.jsonl")
}

struct Shared {
    cfg: Config,
    agent: String,
    hosts: Vec<String>,
    /// Expected in `Proxy-Authorization`. Other sandboxed agents may reach the port.
    secret: String,
    refused: Mutex<BTreeMap<String, u32>>,
}
pub(crate) struct Proxy {
    port: u16,
    token: String,
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}
impl Proxy {
    pub fn open(cfg: &Config, agent: &str, hosts: Vec<String>) -> Result<Self> {
        ensure!(
            tokio::runtime::Handle::try_current().is_ok(),
            "the proxy needs a runtime"
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let listener = TcpListener::from_std(listener)?;
        let token = uuid::Uuid::new_v4().simple().to_string();
        let shared = Arc::new(Shared {
            cfg: cfg.clone(),
            agent: agent.into(),
            hosts,
            secret: hub_store::hash(STANDARD.encode(format!("ah:{token}")).as_bytes()),
            refused: Mutex::default(),
        });
        let all = shared.clone();
        let task = tokio::spawn(async move {
            // Ends every connection when the agent ends.
            let mut open = JoinSet::new();
            loop {
                tokio::select! {
                    connection = listener.accept(), if open.len() < CONNECTIONS => {
                        let Ok((stream, _)) = connection else {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue
                        };
                        let shared = all.clone();
                        open.spawn(async move {
                            let _ = shared.serve(stream).await;
                        });
                    }
                    Some(_) = open.join_next(), if !open.is_empty() => {}
                }
            }
        });
        Ok(Self {
            port,
            token,
            shared,
            task,
        })
    }
    /// Rules after a policy without any network.
    pub fn rules(&self) -> String {
        let mut rules = format!(
            "(allow network-outbound (remote ip \"localhost:{}\"))\n\
             (allow mach-lookup (global-name \"com.apple.trustd\") (global-name \"com.apple.trustd.agent\"))\n",
            self.port
        );
        for port in hub_schema::egress::local_ports(&self.shared.hosts) {
            rules.push_str(&format!(
                "(allow network-bind (local ip \"localhost:{port}\"))\n\
                 (allow network-inbound (local ip \"localhost:{port}\"))\n\
                 (allow network-outbound (remote ip \"localhost:{port}\"))\n"
            ));
        }
        rules
    }
    pub fn environment(&self) -> Vec<(&'static str, String)> {
        let url = format!("http://ah:{}@127.0.0.1:{}", self.token, self.port);
        let mut all: Vec<_> = [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
        ]
        .map(|name| (name, url.clone()))
        .into();
        all.extend(["NO_PROXY", "no_proxy"].map(|n| (n, "localhost,127.0.0.1,::1".into())));
        // Node ignores the variables above without this one.
        all.push(("NODE_USE_ENV_PROXY", "1".into()));
        all
    }
    /// Tells what was refused, also after the proxy is gone.
    pub fn report(&self) -> impl Fn() -> Option<String> + Send + use<> {
        let shared = self.shared.clone();
        move || shared.summary()
    }
}
impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The first line of a request and where it goes.
struct Request {
    tunnel: bool,
    host: String,
    port: u16,
    /// What an unencrypted server gets instead of the head.
    head: Vec<u8>,
    authorized: bool,
}
fn parse(head: &str, secret: &str) -> Result<Request> {
    let mut lines = head.split("\r\n");
    let first: Vec<_> = lines.next().unwrap_or_default().split(' ').collect();
    let [method, target, version @ ("HTTP/1.1" | "HTTP/1.0")] = first[..] else {
        anyhow::bail!("unsupported request")
    };
    let token = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic() && b != b':');
    ensure!(token(method), "unsupported method");
    let headers = lines
        .filter(|l| !l.is_empty())
        .map(|l| l.split_once(':').filter(|(name, _)| token(name)))
        .collect::<Option<Vec<_>>>()
        .context("malformed header")?;
    let authorized = headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("proxy-authorization")
            && value.trim().split_once(' ').is_some_and(|(kind, given)| {
                kind.eq_ignore_ascii_case("basic")
                    && hub_store::hash(given.trim().as_bytes()) == secret
            })
    });
    if method == "CONNECT" {
        let (host, port) = split(target).context("invalid host")?;
        return Ok(Request {
            tunnel: true,
            host,
            port: port.context("missing port")?,
            head: vec![],
            authorized,
        });
    }
    let rest = target
        .get(..7)
        .filter(|s| s.eq_ignore_ascii_case("http://"))
        .map(|_| &target[7..])
        .context("only CONNECT and http:// are supported")?;
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let (host, port) = split(authority).context("invalid host")?;
    let slash = if path.starts_with('/') { "" } else { "/" };
    // One request for one host. The next one is checked again.
    let mut out = format!("{method} {slash}{path} {version}\r\nHost: {authority}\r\n");
    for (name, value) in headers {
        let hop = ["host", "connection", "keep-alive", "upgrade"];
        let lower = name.to_ascii_lowercase();
        if !lower.starts_with("proxy-") && !hop.contains(&lower.as_str()) {
            out.push_str(&format!("{name}:{value}\r\n"));
        }
    }
    out.push_str("Connection: close\r\n\r\n");
    Ok(Request {
        tunnel: false,
        host,
        port: port.unwrap_or(80),
        head: out.into_bytes(),
        authorized,
    })
}
async fn answer(stream: &mut TcpStream, status: &str, extra: &str, text: &str) -> Result<()> {
    let text = format!("{text}\n");
    let head = format!(
        "HTTP/1.1 {status}\r\n{extra}Content-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        text.len()
    );
    stream.write_all((head + &text).as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}
impl Shared {
    /// The refused hosts in one sentence, the most frequent first.
    fn summary(&self) -> Option<String> {
        let mut all: Vec<_> = self.refused.lock().ok()?.clone().into_iter().collect();
        all.retain(|(name, _)| !EXTRAS.contains(&name.as_str()));
        all.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        let names: Vec<_> = all.iter().take(5).map(|(name, _)| name.as_str()).collect();
        let more = match all.len().saturating_sub(5) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        (!names.is_empty()).then(|| {
            format!(
                "the allowlist of hosts refused {}{more}. `ah sandbox status` explains it",
                names.join(", ")
            )
        })
    }
    async fn serve(&self, mut stream: TcpStream) -> Result<()> {
        let (head, rest) = timeout(PATIENCE, read_head(&mut stream)).await??;
        let request = match parse(&head, &self.secret) {
            Ok(request) => request,
            Err(e) => {
                return answer(
                    &mut stream,
                    "400 Bad Request",
                    "",
                    &format!("agenthub: {e}"),
                )
                .await;
            }
        };
        if !request.authorized {
            return answer(
                &mut stream,
                "407 Proxy Authentication Required",
                "Proxy-Authenticate: Basic realm=\"agenthub\"\r\n",
                "agenthub: this proxy belongs to one agent",
            )
            .await;
        }
        let (host, port) = (request.host.as_str(), request.port);
        // The servers of the agent on this machine do not need a proxy.
        let known = permits(&self.hosts, host, port) && !hub_schema::egress::local(host);
        if !known {
            self.refuse(host, port, "not in the allowlist");
            let text = format!(
                "agenthub: {host}:{port} is not in the allowlist of this agent. The user can run `ah sandbox allow --host {host}` outside of it"
            );
            return answer(
                &mut stream,
                "403 Blocked by the allowlist of agenthub",
                "",
                &text,
            )
            .await;
        }
        let addresses: Vec<SocketAddr> = match timeout(PATIENCE, lookup_host((host, port))).await {
            Ok(Ok(all)) => all.collect(),
            _ => vec![],
        };
        if addresses.is_empty() {
            let text = format!("agenthub: {host} was not found");
            return answer(&mut stream, "502 Host not found", "", &text).await;
        }
        // The checked addresses are the ones that are used, so a second answer of the
        // name server cannot change them.
        if !addresses
            .iter()
            .all(|a| reachable(&self.cfg, a.ip(), false))
        {
            self.refuse(host, port, "private address");
            let text = format!("agenthub: {host} leads to a private address");
            return answer(&mut stream, "403 Private address", "", &text).await;
        }
        let mut server = None;
        for address in addresses.iter().take(6) {
            if let Ok(Ok(s)) = timeout(PATIENCE / 2, TcpStream::connect(address)).await {
                server = Some(s);
                break;
            }
        }
        let Some(mut server) = server else {
            let text = format!("agenthub: {host}:{port} does not answer");
            return answer(&mut stream, "504 No answer", "", &text).await;
        };
        let _ = (stream.set_nodelay(true), server.set_nodelay(true));
        if request.tunnel {
            stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await?;
        } else {
            server.write_all(&request.head).await?;
        }
        server.write_all(&rest).await?;
        copy_bidirectional(&mut stream, &mut server).await?;
        Ok(())
    }
    fn refuse(&self, host: &str, port: u16, reason: &str) {
        // An agent chooses these names, and could put a secret into one.
        let name: String = hub_redact::clean(host).chars().take(120).collect();
        let name = format!("{name}:{port}");
        {
            let Ok(mut refused) = self.refused.lock() else {
                return;
            };
            if let Some(n) = refused.get_mut(&name) {
                *n += 1;
                return;
            }
            if refused.len() >= NAMES {
                return;
            }
            refused.insert(name.clone(), 1);
        }
        if !hub_schema::plain_terminal() && !self.cfg.quiet && !EXTRAS.contains(&name.as_str()) {
            hub_schema::notice(&format!("{} was refused {name} ({reason})", self.agent));
        }
        let line = serde_json::json!({"time":now(),"agent":self.agent,"host":name,"reason":reason});
        let _ = cache_append(&log(&self.cfg), &format!("{line}\n"), LOG_BYTES);
    }
}
/// The head of a request, and what was sent after it.
async fn read_head(stream: &mut TcpStream) -> Result<(String, Vec<u8>)> {
    let mut bytes = Vec::with_capacity(1024);
    loop {
        ensure!(stream.read_buf(&mut bytes).await? > 0, "closed");
        // The end may be split between two reads.
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = bytes.split_off(end + 4);
            return Ok((String::from_utf8(bytes)?, rest));
        }
        ensure!(bytes.len() <= HEAD, "oversized head");
    }
}
/// The host of an address in the settings of an account.
pub(crate) fn host_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let (host, port) = split(authority.rsplit('@').next()?)?;
    let usual = if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let host = if host.contains(':') {
        format!("[{}]", normal(&host)?)
    } else {
        host
    };
    Some(format!("{host}:{}", port.unwrap_or(usual)))
}

#[cfg(test)]
mod tests {
    use super::*;
    async fn ask(proxy: &Proxy, text: String) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", proxy.port)).await.unwrap();
        s.write_all(text.as_bytes()).await.unwrap();
        let mut out = vec![];
        let _ = timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).into_owned()
    }
    fn login(proxy: &Proxy) -> String {
        let basic = STANDARD.encode(format!("ah:{}", proxy.token));
        format!("Proxy-Authorization: Basic {basic}\r\n")
    }
    #[test]
    fn heads() {
        let r = parse(
            "GET http://a.org:8080/x?q HTTP/1.1\r\nHost: evil.org\r\nProxy-Connection: x\r\nConnection: keep-alive\r\nA: b\r\n\r\n",
            "",
        )
        .unwrap();
        assert_eq!((r.host.as_str(), r.port, r.tunnel), ("a.org", 8080, false));
        assert_eq!(
            String::from_utf8(r.head).unwrap(),
            "GET /x?q HTTP/1.1\r\nHost: a.org:8080\r\nA: b\r\nConnection: close\r\n\r\n"
        );
        for bad in [
            "CONNECT a.org HTTP/1.1\r\n\r\n",
            "CONNECT a.org:x HTTP/1.1\r\n\r\n",
            "CONNECT a.org@b.org:443 HTTP/1.1\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: a.org\r\n\r\n",
            "GET http://u@a.org/ HTTP/1.1\r\n\r\n",
            "GET https://a.org/ HTTP/1.1\r\n\r\n",
            "GET http://a.org/ HTTP/2\r\n\r\n",
            "GET http://a.org/ HTTP/1.1\r\nbad header\r\n\r\n",
            "é",
        ] {
            assert!(parse(bad, "").is_err(), "{bad}");
        }
        for (url, host) in [
            ("https://a.org/v1", "a.org:443"),
            ("http://u:p@localhost:80/", "localhost:80"),
        ] {
            assert_eq!(host_of(url).as_deref(), Some(host));
        }
    }
    #[tokio::test]
    async fn refuses_and_forwards() -> Result<()> {
        let t = tempfile::tempdir()?;
        let server = TcpListener::bind("127.0.0.1:0").await?;
        let port = server.local_addr()?.port();
        let cfg = Config {
            home: t.path().into(),
            ..Default::default()
        };
        let hosts = vec!["listed.invalid".into(), format!("localhost:{port}")];
        let proxy = Proxy::open(&cfg, "codex", hosts)?;
        let auth = login(&proxy);
        let connect = |host: &str, auth: &str| format!("CONNECT {host} HTTP/1.1\r\n{auth}\r\n");
        assert!(
            ask(&proxy, connect("listed.invalid:443", ""))
                .await
                .starts_with("HTTP/1.1 407")
        );
        assert!(
            ask(
                &proxy,
                connect(
                    "listed.invalid:443",
                    "Proxy-Authorization: Basic YWg6eA==\r\n"
                )
            )
            .await
            .starts_with("HTTP/1.1 407")
        );
        assert!(
            ask(&proxy, connect("listed.invalid:443", &auth))
                .await
                .starts_with("HTTP/1.1 502")
        );
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        for host in [
            "other.example:443".into(),
            "listed.invalid:22".into(),
            format!("127.0.0.1:{port}"),
            "169.254.169.254:80".into(),
            format!("{secret}.evil.example:443"),
        ] {
            let text = ask(&proxy, connect(&host, &auth)).await;
            assert!(text.starts_with("HTTP/1.1 403"), "{host}: {text}");
            assert!(text.contains("ah sandbox allow"), "{text}");
        }
        ask(&proxy, connect("other.example:443", &auth)).await;
        assert!(
            proxy.report()()
                .unwrap()
                .contains("refused other.example:443, ")
        );
        let log = std::fs::read_to_string(super::log(&cfg))?;
        assert_eq!(log.lines().count(), 5, "{log}");
        assert!(!log.contains(&secret[4..]) && !log.contains(&proxy.token));

        // Nothing answers any more once the agent is gone.
        let port = proxy.port;
        drop(proxy);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
        Ok(())
    }
    #[tokio::test]
    async fn a_listed_private_address_is_forwarded() -> Result<()> {
        let t = tempfile::tempdir()?;
        // The address of this machine in its network, which `allow_private` may name.
        let probe = std::net::UdpSocket::bind("0.0.0.0:0")?;
        if probe.connect("192.0.2.1:9").is_err() {
            return Ok(());
        }
        let ip = probe.local_addr()?.ip();
        let server = TcpListener::bind((ip, 0)).await?;
        let port = server.local_addr()?.port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = server.accept().await {
                let mut bytes = [0; 512];
                // Closing with unread data would reset the connection.
                let mut n = 0;
                while !bytes[..n].ends_with(b"body") && !bytes[..n].ends_with(b"hello") {
                    match s.read(&mut bytes[n..]).await.unwrap() {
                        0 => break,
                        more => n += more,
                    }
                }
                s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                s.write_all(&bytes[..n]).await.unwrap();
            }
        });
        let mut cfg = Config {
            home: t.path().into(),
            ..Default::default()
        };
        let hosts = vec![format!("{ip}:{port}")];
        let get = format!("GET http://{ip}:{port}/x HTTP/1.1\r\nHost: evil.example\r\n");
        let proxy = Proxy::open(&cfg, "codex", hosts.clone())?;
        let text = ask(&proxy, format!("{get}{}\r\n", login(&proxy))).await;
        assert!(!ip.is_ipv4() || text.contains("private address"), "{text}");

        cfg.allow_private = vec![ip];
        let proxy = Proxy::open(&cfg, "codex", hosts)?;
        let text = ask(&proxy, format!("{get}{}\r\nbody", login(&proxy))).await;
        assert!(
            text.contains("GET /x HTTP/1.1") && text.contains("body"),
            "{text}"
        );
        assert!(!text.contains("evil") && !text.contains("Proxy-"), "{text}");
        let tunnel = format!("CONNECT {ip}:{port} HTTP/1.1\r\n{}\r\nhello", login(&proxy));
        let text = ask(&proxy, tunnel).await;
        assert!(
            text.contains("established") && text.ends_with("hello"),
            "{text}"
        );
        Ok(())
    }
}
