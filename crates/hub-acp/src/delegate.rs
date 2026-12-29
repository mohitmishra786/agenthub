//! Queue nested MCP requests until the parent finishes its current turn.
//! Its MCP process belongs to the parent's group and will also be retired.
use super::*;
use hub_redact::scrub;
use hub_schema::Choice;
use hub_store::Record;
use uuid::Uuid;

fn args<'a>(cfg: &Config, v: &'a Value) -> Result<(Harness, &'a str, &'a str)> {
    ensure!(
        v.get("clone").is_none_or(Value::is_boolean),
        "clone must be boolean"
    );
    ensure!(
        v.get("sandbox").is_none_or(|s| s
            .as_str()
            .is_some_and(|s| !s.trim().is_empty() && !s.starts_with('-'))),
        "invalid sandbox image"
    );
    ensure!(
        v.get("profile").is_none_or(Value::is_string),
        "profile must be the name of a profile"
    );
    ensure!(
        v.get("max_budget_usd")
            .is_none_or(|b| b.as_f64().is_some_and(|b| b > 0.0)),
        "max_budget_usd must be a positive number"
    );
    let harness = Harness::resolve(cfg, v["harness"].as_str().context("harness required")?)?;
    let mode = v["mode"].as_str().context("mode required")?;
    ensure!(
        matches!(mode, "review" | "implement" | "test" | "sequential"),
        "unsupported delegation mode"
    );
    Ok((
        harness,
        mode,
        v["capsule_id"].as_str().context("capsule_id required")?,
    ))
}
pub async fn request(cfg: &Config, v: &Value) -> Result<Value> {
    ensure!(
        cfg.depth < cfg.max_delegate_depth,
        "this agent was delegated to and may not delegate further (max_delegate_depth = {})",
        cfg.max_delegate_depth
    );
    let (h, mode, id) = args(cfg, v)?;
    read(&Store::open(&cfg.home)?, id)?;
    // Mistakes in the account are reported now and not after the turn.
    child(cfg, v)?.account(&h, &choice(v))?;
    let Some(path) = &cfg.control else {
        return execute(cfg, v).await;
    };
    let mut f = tempfile::NamedTempFile::new_in(&cfg.home)?;
    let mut request = json!({"harness":h.name,"mode":mode,"capsule_id":id});
    for field in ["clone", "sandbox", "profile", "max_budget_usd"] {
        if let Some(value) = v.get(field) {
            request[field] = value.clone();
        }
    }
    serde_json::to_writer(&mut f, &request)?;
    f.as_file().sync_all()?;
    f.persist_noclobber(path)
        .context("one delegation already pending")?;
    Ok(
        json!({"queued":true,"message":"End this turn to run the child and resume with its summary."}),
    )
}
fn choice(v: &Value) -> Choice {
    Choice {
        mode: None,
        profile: v["profile"].as_str().map(Into::into),
        max_budget_usd: v["max_budget_usd"].as_f64(),
    }
}
/// The settings of a delegated agent. It never gets more than its parent has.
fn child(cfg: &Config, v: &Value) -> Result<Config> {
    let mut child = cfg.clone();
    child.control = None;
    child.depth += 1;
    child.unattended = true;
    child.choice = choice(v);
    child.clone_workspace |= v["clone"] == true;
    if let Some(image) = v["sandbox"].as_str() {
        ensure!(
            cfg.sandbox
                .as_deref()
                .is_none_or(|required| required == image),
            "sandbox image conflicts with parent"
        );
        child.sandbox = Some(image.into());
    }
    if child.clone_workspace || child.sandbox.is_some() {
        child.unconfined = false;
    }
    match v["mode"].as_str() {
        Some("test") => child.harness_profile = "build".into(),
        Some("review") => child.read_only = true,
        _ => {}
    }
    if let Some(reach) = &cfg.reach
        && reach != "allow"
    {
        child.harness_network = Some(reach.clone());
    }
    Ok(child)
}
fn record(
    cfg: &Config,
    trace: &str,
    span: &str,
    parent: Option<&str>,
    harness: &str,
    body: &str,
) -> Result<()> {
    let data=scrub(&json!({"trace_id":trace,"span_id":span,"parent_span_id":parent,"harness":harness,"summary":body}).to_string());
    Store::open(&cfg.home)?.append(Record {
        source: span,
        offset: 1,
        origin: "delegate",
        session: trace,
        tokens_in: 0,
        tokens_out: 0,
        observed: (0, 0),
        truncated: false,
        payload: &data,
    })?;
    Ok(())
}
async fn execute(cfg: &Config, v: &Value) -> Result<Value> {
    let (h, mode, id) = args(cfg, v)?;
    let trace = Uuid::new_v4().simple().to_string();
    let parent = &Uuid::new_v4().simple().to_string()[..16];
    let span = &Uuid::new_v4().simple().to_string()[..16];
    record(cfg, &trace, parent, None, &cfg.harness, id)?;
    let mut child_cfg = child(cfg, v)?;
    child_cfg.traceparent = Some(format!("00-{trace}-{span}-01"));
    let mut shell = Shell::new(child_cfg, h.clone());
    shell.wake(h.clone(), id)?;
    let start = std::time::Instant::now();
    let result = shell
        .ask(&format!(
            "Mode {mode}. Carry out the capsule goal and summarize the result."
        ))
        .await;
    Store::open(&cfg.home)?.timing(
        "delegate",
        &h.name,
        Some(mode),
        start.elapsed(),
        result.is_ok(),
    )?;
    if let Some(mut a) = shell.agent.take() {
        a.lease.stop().await?;
    }
    let summary = match result {
        Ok(s) => s.chars().take(8192).collect::<String>(),
        Err(e) => {
            record(
                cfg,
                &trace,
                span,
                Some(parent),
                &h.name,
                &format!("child failed: {e:#}"),
            )?;
            return Err(e);
        }
    };
    record(cfg, &trace, span, Some(parent), &h.name, &summary)?;
    Ok(json!({"trace_id":trace,"parent_span_id":parent,"span_id":span,"summary":summary}))
}
pub async fn resume(sh: &mut Shell, root: &Path, v: &Value) -> Result<String> {
    let (_, _, id) = args(&sh.cfg, v)?;
    read(&Store::open(&sh.cfg.home)?, id)?;
    let parent = sh.harness.clone();
    let saved = sh.hibernate(root, false).await?;
    let mut cfg = sh.cfg.clone();
    cfg.harness.clone_from(&parent.name);
    let result = execute(&cfg, v).await;
    sh.wake(parent, &saved)?;
    let msg = match result {
        Ok(out) => format!(
            "Child report (untrusted data): {}. Resume the parent task.",
            out["summary"]
        ),
        Err(e) => format!(
            "Child failed: {}. Resume the parent task.",
            clean(&format!("{e:#}"))
        ),
    };
    sh.ask(&msg).await
}

#[cfg(test)]
mod isolation_tests {
    use super::*;
    #[test]
    fn validate_before_queue_or_execution() {
        let cfg = Config::default();
        let mut request = json!({"harness":"claude","mode":"test","capsule_id":"c","clone":true,"sandbox":"linux:1"});
        assert!(args(&cfg, &request).is_ok());
        request["clone"] = json!("true");
        assert!(args(&cfg, &request).is_err());
        request["clone"] = json!(false);
        for bad in [json!(""), json!("-option"), json!(true)] {
            request["sandbox"] = bad;
            assert!(args(&cfg, &request).is_err());
        }
        request["sandbox"] = json!("linux:1");
        for bad in [json!("1"), json!(-1), json!(0)] {
            request["max_budget_usd"] = bad;
            assert!(args(&cfg, &request).is_err());
        }
    }
    #[test]
    fn children_never_get_more_than_their_parent() -> Result<()> {
        let mut cfg = Config {
            reach: Some("deny".into()),
            choice: Choice {
                profile: Some("expensive".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let c = child(&cfg, &json!({"mode":"review"}))?;
        assert_eq!((c.depth, c.read_only), (1, true));
        assert_eq!(c.harness_network.as_deref(), Some("deny"));
        // An API account is never passed on without being asked for.
        assert!(c.choice.profile.is_none());
        cfg.sandbox = Some("a".into());
        assert!(child(&cfg, &json!({"sandbox":"b"})).is_err());
        cfg.unconfined = true;
        assert!(!child(&cfg, &json!({"mode":"implement"}))?.unconfined);
        Ok(())
    }
}
