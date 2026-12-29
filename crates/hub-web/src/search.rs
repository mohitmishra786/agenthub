use crate::fetch::{backend, client, limited};
use anyhow::{Result, ensure};
use hub_redact::{clean, scrub};
use hub_schema::Config;
use hub_store::Store;
use reqwest::Url;
use serde_json::{Value, json};

fn address(cfg: &Config, name: &str) -> Result<Url> {
    let default = match name {
        "exa" => "https://api.exa.ai/search",
        "parallel" => "https://api.parallel.ai/v1beta/search",
        "brave" => "https://api.search.brave.com/res/v1/web/search",
        "linkup" => "https://api.linkup.so/v1/search",
        _ => anyhow::bail!("unknown provider"),
    };
    let url = Url::parse(
        cfg.provider_urls
            .get(name)
            .map(String::as_str)
            .unwrap_or(default),
    )?;
    ensure!(
        url.scheme() == "https" || crate::fetch::local(&url),
        "insecure search service"
    );
    Ok(url)
}
async fn provider(cfg: &Config, name: &str, key: &str, q: &str) -> Result<Value> {
    let url = address(cfg, name)?;
    let c = client(cfg, &url, true).await?;
    let request = match name {
        "exa" => c
            .post(url)
            .header("x-api-key", key)
            .json(&json!({"query":q,"numResults":8})),
        "parallel" => c
            .post(url)
            .header("x-api-key", key)
            .header("parallel-beta", "search-extract-2025-10-10")
            .json(&json!({"objective":q,"search_queries":[q]})),
        "brave" => c
            .get(url)
            .header("X-Subscription-Token", key)
            .query(&[("q", q)]),
        _ => c
            .post(url)
            .bearer_auth(key)
            .json(&json!({"q":q,"depth":"standard","outputType":"searchResults"})),
    };
    let res = request.send().await?;
    ensure!(res.status().is_success(), "search provider unavailable");
    let v: Value = serde_json::from_str(&limited(res).await?)?;
    let results=v.pointer("/web/results").unwrap_or(&v["results"]).as_array().into_iter().flatten().take(10).map(|v|json!({
        "title":v.get("title").unwrap_or(&v["name"]),"url":v["url"],
        "snippet":v.get("description").or_else(||v.get("content")).or_else(||v.get("excerpts"))
    })).collect::<Vec<_>>();
    ensure!(!results.is_empty(), "no matches");
    Ok(json!(results))
}
pub async fn search(cfg: &Config, query: &str) -> Result<Value> {
    search_with(cfg, query, |provider| cfg.key(provider)).await
}
/// Names what is missing, or what went wrong.
fn explain(cfg: &Config, failures: &[String]) -> anyhow::Error {
    if !failures.is_empty() {
        return anyhow::anyhow!(
            "no search provider returned results ({})",
            failures.join(", ")
        );
    }
    let names: Vec<_> = cfg
        .providers
        .iter()
        .map(|p| format!("{}_API_KEY", p.to_ascii_uppercase()))
        .collect();
    anyhow::anyhow!(
        "web_search has no provider. Set one of {} in the environment of the hub, or name a Keychain item under [keychain] in config.toml. web_fetch works without a key",
        names.join(", ")
    )
}
async fn search_with(
    cfg: &Config,
    query: &str,
    key_for: impl Fn(&str) -> Option<String>,
) -> Result<Value> {
    let q = clean(query);
    let k = format!("search:{q}");
    if let Some(data) = Store::open(&cfg.home)?.cached(&k)? {
        return Ok(serde_json::from_slice(
            scrub(std::str::from_utf8(&data)?).as_bytes(),
        )?);
    }
    let (mut result, mut failures) = (None, vec![]);
    if let Ok(url) = Url::parse(&q)
        && let Ok(llms) = url.join("/llms.txt")
        && let Ok((200, text)) = backend().fetch(cfg, llms.as_str()).await
        && !text.trim().is_empty()
        && !text.contains("<html")
    {
        result = Some(json!({"llms":text.chars().take(12000).collect::<String>()}));
    }
    if result.is_none() {
        for name in &cfg.providers {
            if let Some(list) = &cfg.hosts {
                let url = address(cfg, name)?;
                let (host, port) = (url.host_str(), url.port_or_known_default());
                if !host
                    .zip(port)
                    .is_some_and(|(h, p)| hub_schema::egress::permits(list, h, p))
                {
                    failures.push(format!("{name}: its host is not in allow_hosts"));
                    continue;
                }
            }
            let Some(key) = key_for(name) else { continue };
            match provider(cfg, name, &key, &q).await {
                Ok(hits) => {
                    result = Some(hits);
                    break;
                }
                Err(e) => failures.push(format!("{name}: {e:#}")),
            }
        }
    }
    let out = scrub(&result.ok_or_else(|| explain(cfg, &failures))?.to_string());
    Store::open(&cfg.home)?.cache(&k, &out, cfg.cache_secs)?;
    Ok(serde_json::from_slice(out.as_bytes())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    #[tokio::test]
    async fn a_missing_key_is_named() -> Result<()> {
        let t = tempfile::tempdir()?;
        let cfg = Config::open(t.path().into())?;
        let error = search_with(&cfg, "x", |_| None).await.unwrap_err();
        for name in ["EXA", "BRAVE", "PARALLEL", "LINKUP"] {
            assert!(error.to_string().contains(&format!("{name}_API_KEY")));
        }
        Ok(())
    }
    #[tokio::test]
    async fn provider_failover_and_cache() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            for status in [429, 500, 200] {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap();
                assert!(n > 0);
                let body = r#"{"results":[{"title":"docs","url":"https://example.org/","description":"Cookie: secret"}]}"#;
                s.write_all(format!("HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            }
        });
        let t = tempfile::tempdir()?;
        let mut cfg = Config::open(t.path().into())?;
        for name in &cfg.providers {
            cfg.provider_urls.insert(name.clone(), base.clone());
        }
        let first = search_with(&cfg, "example", |_| Some("test".into())).await?;
        assert_eq!(first[0]["title"], "docs");
        assert!(!first.to_string().contains("secret"));
        server.await?;
        assert_eq!(first, search_with(&cfg, "example", |_| None).await?);
        Ok(())
    }
}
