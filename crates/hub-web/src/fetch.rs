//! Resolve and pin each hop separately, including redirects.
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use hub_redact::clean;
use hub_schema::Config;
use reqwest::Url;
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

pub const MAX_BODY: usize = 4 * 1024 * 1024;
pub fn allowed(cfg: &Config, ip: IpAddr, explicit_local: bool) -> bool {
    let ip = ip.to_canonical();
    if ip.is_loopback() {
        return explicit_local
            && (ip == IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
                || ip == IpAddr::V6(std::net::Ipv6Addr::LOCALHOST));
    }
    if ip.is_multicast() || ip.is_unspecified() {
        return false;
    }
    match ip {
        IpAddr::V4(a) => {
            if a.is_link_local()
                || a.is_broadcast()
                || a.octets()[0] == 0
                || a.octets()[0] >= 240
                || a.octets() == [100, 100, 100, 200]
            {
                return false;
            }
            (!a.is_private() && !(a.octets()[0] == 100 && (64..128).contains(&a.octets()[1])))
                || cfg.allow_private.contains(&ip)
        }
        IpAddr::V6(a) => {
            if a.is_unicast_link_local() || a.segments() == [0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254] {
                return false;
            }
            !a.is_unique_local() || cfg.allow_private.contains(&ip)
        }
    }
}
/// Whether an address stays on this machine.
pub fn loopback(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https") && url.username().is_empty() && local(&url)
    })
}
pub fn local(url: &Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}
pub async fn validate(cfg: &Config, url: &Url, allow_local: bool) -> Result<SocketAddr> {
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none(),
        "only HTTP(S) URLs without credentials"
    );
    let host = url
        .host_str()
        .context("host required")?
        .trim_matches(['[', ']']);
    ensure!(
        host.trim_end_matches('.') != "metadata.google.internal",
        "metadata host blocked"
    );
    ensure!(!local(url) || allow_local, "loopback redirect blocked");
    let port = url.port_or_known_default().context("missing port")?;
    let addrs = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((host, port)),
    )
    .await??
    .collect::<Vec<_>>();
    checked_address(cfg, &addrs, allow_local && local(url))
}
fn checked_address(cfg: &Config, addrs: &[SocketAddr], explicit_local: bool) -> Result<SocketAddr> {
    ensure!(
        addrs.iter().all(|a| allowed(cfg, a.ip(), explicit_local)
            && (!explicit_local || a.ip().to_canonical().is_loopback())),
        "network destination blocked"
    );
    addrs.first().copied().context("empty DNS response")
}
pub async fn client(cfg: &Config, url: &Url, allow_local: bool) -> Result<reqwest::Client> {
    let addr = validate(cfg, url, allow_local).await?;
    Ok(reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve(url.host_str().unwrap(), addr)
        .timeout(Duration::from_secs(cfg.timeout_secs))
        .build()?)
}
pub async fn limited(mut r: reqwest::Response) -> Result<String> {
    let mut body = Vec::new();
    while let Some(chunk) = r.chunk().await? {
        ensure!(body.len() + chunk.len() <= MAX_BODY, "response too large");
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}
pub enum Hop {
    Next(String),
    Body(u16, String),
}
#[async_trait]
pub trait HttpFetcher: Send + Sync {
    async fn hop(&self, cfg: &Config, url: &Url, allow_local: bool) -> Result<Hop>;
    async fn fetch(&self, cfg: &Config, raw: &str) -> Result<(u16, String)> {
        let mut url = Url::parse(raw)?;
        let mut allow = local(&url);
        for _ in 0..6 {
            match self.hop(cfg, &url, allow).await? {
                Hop::Next(next) => {
                    url = url.join(&next)?;
                    allow &= local(&url);
                }
                Hop::Body(code, text) => return Ok((code, text)),
            }
        }
        anyhow::bail!("too many redirects")
    }
}
pub struct Rustls;
#[async_trait]
impl HttpFetcher for Rustls {
    async fn hop(&self, cfg: &Config, url: &Url, allow_local: bool) -> Result<Hop> {
        let r = client(cfg, url, allow_local)
            .await?
            .get(url.clone())
            .send()
            .await
            .map_err(|e| e.without_url())?;
        if r.status().is_redirection() {
            return Ok(Hop::Next(
                r.headers()
                    .get("location")
                    .context("missing redirect")?
                    .to_str()?
                    .into(),
            ));
        }
        Ok(Hop::Body(r.status().as_u16(), limited(r).await?))
    }
}
#[cfg(feature = "wreq-impersonate")]
pub struct Wreq;
#[cfg(feature = "wreq-impersonate")]
#[async_trait]
impl HttpFetcher for Wreq {
    async fn hop(&self, cfg: &Config, url: &Url, allow_local: bool) -> Result<Hop> {
        use futures_util::StreamExt;
        let addr = validate(cfg, url, allow_local).await?;
        let r = wreq::Client::builder()
            .emulation(wreq_util::Emulation::Chrome147)
            .no_proxy()
            .redirect(wreq::redirect::Policy::none())
            .resolve(url.host_str().unwrap().to_owned(), addr)
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .build()?
            .get(url.as_str())
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("fetch failed"))?;
        if r.status().is_redirection() {
            return Ok(Hop::Next(
                r.headers()
                    .get("location")
                    .context("missing redirect")?
                    .to_str()?
                    .into(),
            ));
        }
        let code = r.status().as_u16();
        let mut bytes = Vec::new();
        let mut chunks = r.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk?;
            ensure!(bytes.len() + chunk.len() <= MAX_BODY, "response too large");
            bytes.extend_from_slice(&chunk);
        }
        Ok(Hop::Body(
            code,
            String::from_utf8_lossy(&bytes).into_owned(),
        ))
    }
}
pub fn backend() -> &'static dyn HttpFetcher {
    #[cfg(feature = "wreq-impersonate")]
    {
        &Wreq
    }
    #[cfg(not(feature = "wreq-impersonate"))]
    {
        &Rustls
    }
}
pub fn extract(url: &str, html: &str) -> Result<String> {
    use regex::Regex;
    use std::sync::LazyLock;
    static SCRIPTS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<script\b([^>]*)>(.*?)</script\s*>").unwrap());
    for script in SCRIPTS.captures_iter(html) {
        let body = script[2].trim();
        let json = if ["__NEXT_DATA__", "__NUXT_DATA__", "application/ld+json"]
            .iter()
            .any(|m| script[1].contains(m))
        {
            Some(body)
        } else if body.starts_with("window.__NUXT__") || body.starts_with("window.__remixContext") {
            body.split_once('=')
                .map(|(_, v)| v.trim().trim_end_matches(';'))
        } else {
            None
        };
        if let Some(s) = json
            && serde_json::from_str::<serde_json::Value>(s).is_ok()
        {
            return Ok(clean(s));
        }
    }
    let article = dom_smoothie::Readability::new(html, Some(url), None)
        .ok()
        .and_then(|mut r| r.parse().ok())
        .map(|a| a.content.to_string());
    let md = html_to_markdown_rs::convert(article.as_deref().unwrap_or(html), None)?
        .content
        .unwrap_or_default();
    Ok(clean(md.trim()))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn network_boundaries() -> Result<()> {
        let cfg = Config::default();
        for raw in [
            "http://169.254.169.254",
            "http://[fd00:ec2::254]",
            "http://10.0.0.1",
            "http://[::ffff:169.254.1.1]",
            "http://metadata.google.internal",
            "file:///etc/passwd",
        ] {
            assert!(
                validate(&cfg, &Url::parse(raw)?, true).await.is_err(),
                "{raw}"
            );
        }
        validate(&cfg, &Url::parse("http://127.0.0.1")?, true).await?;
        assert!(
            validate(&cfg, &Url::parse("http://127.0.0.1")?, false)
                .await
                .is_err()
        );
        Ok(())
    }
    #[test]
    fn hydration() -> Result<()> {
        for script in [
            r#"<script id="__NEXT_DATA__">{"a":42}</script>"#,
            r#"<script>window.__NUXT__ = {"a":42};</script>"#,
            r#"<script>window.__remixContext={"a":42}</script>"#,
            r#"<script type="application/ld+json">{"a":42}</script>"#,
        ] {
            assert_eq!(extract("http://localhost", script)?, r#"{"a":42}"#);
        }
        Ok(())
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    struct Redirect(&'static str);
    #[async_trait]
    impl HttpFetcher for Redirect {
        async fn hop(&self, cfg: &Config, url: &Url, allow: bool) -> Result<Hop> {
            validate(cfg, url, allow).await?;
            // Literal IPs only, no external connections.
            Ok(match url.path() {
                "/start" => Hop::Next(self.0.into()),
                "/away" => Hop::Next("http://127.0.0.1/back".into()),
                _ => Hop::Body(200, String::new()),
            })
        }
    }
    #[tokio::test]
    async fn loopback_public_loopback_is_denied() {
        let result = Redirect("https://8.8.8.8/away")
            .fetch(&Config::default(), "http://127.0.0.1/start")
            .await;
        assert!(result.unwrap_err().to_string().contains("loopback"));
    }
    #[tokio::test]
    async fn public_to_local_is_denied() {
        for dest in [
            "//localhost/back",
            "http://[::1]/",
            "http://127.1/",
            "http://2130706433/",
        ] {
            assert!(
                Redirect(dest)
                    .fetch(&Config::default(), "https://8.8.8.8/start")
                    .await
                    .is_err()
            );
        }
    }
    #[tokio::test]
    async fn local_chain_is_allowed() -> Result<()> {
        for target in ["http://[::1]/", "http://127.0.0.1/", "/end"] {
            Redirect(target)
                .fetch(&Config::default(), "http://localhost/start")
                .await?;
        }
        Ok(())
    }
    #[tokio::test]
    async fn metadata_never_allowlisted() -> Result<()> {
        for ip in [
            "169.254.1.1",
            "169.254.169.254",
            "::ffff:169.254.169.254",
            "fd00:ec2::254",
            "fe80::2",
            "100.100.100.200",
        ] {
            let addr: IpAddr = ip.parse()?;
            let cfg = Config {
                allow_private: vec![addr, addr.to_canonical()],
                ..Config::default()
            };
            assert!(!allowed(&cfg, addr, true));
        }
        for dest in [
            "http://METADATA.GOOGLE.INTERNAL./",
            "http://[::ffff:169.254.169.254]/",
            "http://[fd00:ec2::254]/",
        ] {
            assert!(
                Redirect(dest)
                    .fetch(&Config::default(), "http://127.0.0.1/start")
                    .await
                    .is_err()
            );
        }
        Ok(())
    }
    #[test]
    fn mixed_dns_answer_rejected() -> Result<()> {
        let answers = ["8.8.8.8:80".parse()?, "169.254.0.1:80".parse()?];
        assert!(checked_address(&Config::default(), &answers, false).is_err());
        assert!(checked_address(&Config::default(), &answers[..1], true).is_err());
        assert!(checked_address(&Config::default(), &[], false).is_err());
        Ok(())
    }
    #[test]
    fn private_allowlist_is_exact() -> Result<()> {
        for ip in ["10.0.0.1", "192.168.1.1", "172.18.0.1", "fd12::1"] {
            let addr = ip.parse()?;
            let mut cfg = Config::default();
            assert!(!allowed(&cfg, addr, true));
            cfg.allow_private.push(addr);
            assert!(allowed(&cfg, addr, false));
        }
        Ok(())
    }
}
