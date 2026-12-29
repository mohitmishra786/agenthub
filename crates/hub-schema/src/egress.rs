//! Which hosts an agent with `--net allowlist` may reach. The proxy, the web tools and
//! the check of the settings share these rules.
use crate::Config;
use anyhow::{Result, ensure};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The name of the mode in settings and options.
pub const MODE: &str = "allowlist";

/// `example.org`, `*.example.org` for all hosts below it, or `localhost:3000`. Without
/// a port, only 80 and 443 are open.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    host: String,
    below: bool,
    port: Option<u16>,
}
/// The spelling that is compared, or nothing for what cannot be a host.
pub fn normal(host: &str) -> Option<String> {
    let host = host.trim_matches(['[', ']']);
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(ip.to_canonical().to_string());
    }
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    let label = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && l.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    // Numbers in other notations, such as 0x7f.1, would reach an address.
    let number = host
        .rsplit('.')
        .next()
        .is_some_and(|l| l.starts_with(|c: char| c.is_ascii_digit()));
    (host.len() <= 253 && !number && host.split('.').all(label)).then_some(host)
}
/// Separates the port of `host:port` and `[address]:port`.
pub fn split(text: &str) -> Option<(String, Option<u16>)> {
    let whole = || Some((normal(text)?, None));
    if text.parse::<Ipv6Addr>().is_ok() {
        return whole();
    }
    match text.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => {
            let digits = port.bytes().all(|b| b.is_ascii_digit());
            let port = port.parse().ok().filter(|p| digits && *p > 0)?;
            Some((normal(host)?, Some(port)))
        }
        _ => whole(),
    }
}
fn entry(text: &str) -> Result<Entry> {
    let below = text.strip_prefix("*.");
    let parsed = split(below.unwrap_or(text));
    ensure!(
        parsed.is_some(),
        "allow_hosts: expected a host such as example.org, *.example.org or localhost:3000"
    );
    let (host, port) = parsed.unwrap_or_default();
    ensure!(
        below.is_none() || (host.contains('.') && host.parse::<IpAddr>().is_err()),
        "allow_hosts: *. needs a domain with at least two parts"
    );
    ensure!(
        !local(&host) || port.is_some(),
        "allow_hosts: name the port of a local server, as in localhost:3000"
    );
    Ok(Entry {
        host,
        below: below.is_some(),
        port,
    })
}
/// Whether a host in the usual spelling is this machine.
pub fn local(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}
/// Reports the first entry that nobody can understand.
pub fn check(list: &[String]) -> Result<()> {
    list.iter()
        .try_for_each(|e| entry(e.strip_prefix('!').unwrap_or(e)).map(|_| ()))
}
/// Adds the entries of the user to the usual hosts. `!example.org` takes one away.
pub fn combine(mut usual: Vec<String>, own: &[String]) -> Vec<String> {
    let closed: Vec<_> = own.iter().filter_map(|e| e.strip_prefix('!')).collect();
    usual.extend(own.iter().filter(|e| !e.starts_with('!')).cloned());
    usual.retain(|e| !closed.iter().any(|c| c.eq_ignore_ascii_case(e)));
    usual
}
pub fn permits(list: &[String], host: &str, port: u16) -> bool {
    let Some(host) = normal(host) else {
        return false;
    };
    list.iter().filter_map(|e| entry(e).ok()).any(|e| {
        let same = if e.below {
            host.strip_suffix(&e.host)
                .is_some_and(|rest| rest.len() > 1 && rest.ends_with('.'))
        } else {
            host == e.host || (local(&host) && local(&e.host))
        };
        same && e.port.map_or(port == 80 || port == 443, |p| p == port)
    })
}
/// Ports of servers on this machine that are open in both directions.
pub fn local_ports(list: &[String]) -> Vec<u16> {
    let mut ports: Vec<_> = list
        .iter()
        .filter_map(|e| entry(e).ok())
        .filter(|e| local(&e.host))
        .filter_map(|e| e.port)
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}
/// Whether the hub may connect to an address on behalf of an agent: public ones, and
/// private ones that `allow_private` names.
pub fn reachable(cfg: &Config, ip: IpAddr, explicit_local: bool) -> bool {
    let mut ip = ip.to_canonical();
    if let IpAddr::V6(a) = ip
        && a.segments()[..6] == [0x64, 0xff9b, 0, 0, 0, 0]
    {
        // Networks without IPv4 translate its addresses.
        let [.., a, b, c, d] = a.octets();
        ip = Ipv4Addr::new(a, b, c, d).into();
        if ip.is_loopback() {
            return false;
        }
    }
    if ip.is_loopback() {
        return explicit_local && (ip == Ipv4Addr::LOCALHOST || ip == Ipv6Addr::LOCALHOST);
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hosts_and_ports() {
        let list = ["example.org", "*.cdn.org", "db.org:5432", "localhost:3000"].map(String::from);
        check(&list).unwrap();
        for (host, port) in [
            ("example.org", 443),
            ("Example.ORG.", 80),
            ("a.cdn.org", 443),
            ("a.b.cdn.org", 443),
            ("db.org", 5432),
            ("localhost", 3000),
            ("127.0.0.1", 3000),
            ("[::1]", 3000),
        ] {
            assert!(permits(&list, host, port), "{host}:{port}");
        }
        for (host, port) in [
            ("example.org", 22),
            ("www.example.org", 443),
            ("example.org.evil.net", 443),
            ("notexample.org", 443),
            ("cdn.org", 443),
            ("xcdn.org", 443),
            (".cdn.org", 443),
            ("db.org", 443),
            ("localhost", 443),
            ("127.0.0.1", 3001),
            ("example.org@evil.net", 443),
            ("example.org\r\nHost: a", 443),
            ("", 443),
        ] {
            assert!(!permits(&list, host, port), "{host}:{port}");
        }
        assert_eq!(local_ports(&list), [3000]);
        let own = ["!github.com", "a.org"].map(String::from);
        check(&own).unwrap();
        let usual = ["github.com", "pypi.org"].map(String::from).to_vec();
        assert_eq!(combine(usual, &own), ["pypi.org", "a.org"]);
        for bad in [
            "",
            "*",
            "!",
            "*.org",
            "https://example.org",
            "a b",
            "localhost",
            "127.0.0.1",
            "a.org:0",
            "a.org:+1",
            "0x7f.1",
            "2130706433",
            "*.10.0.0.1",
        ] {
            assert!(check(&[bad.into()]).is_err(), "{bad}");
        }
        assert_eq!(split("[2606:4700::1]:443").unwrap().1, Some(443));
        assert_eq!(split("2606:4700::1").unwrap().1, None);
    }
    #[test]
    fn translated_addresses_are_checked() {
        let cfg = Config::default();
        for (ip, open) in [
            ("64:ff9b::a00:1", false),
            ("64:ff9b::7f00:1", false),
            ("64:ff9b::a9fe:a9fe", false),
            ("64:ff9b::808:808", true),
            ("::ffff:10.0.0.1", false),
        ] {
            assert_eq!(reachable(&cfg, ip.parse().unwrap(), true), open, "{ip}");
        }
    }
}
