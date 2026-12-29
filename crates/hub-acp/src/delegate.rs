//! Queue nested MCP requests until the parent finishes its current turn.
//! Its MCP process belongs to the parent's group and will also be retired.
use super::*;
use hub_redact::scrub;
use hub_store::Record;
use uuid::Uuid;

fn args(v: &Value) -> Result<(HarnessKind, &str, &str)> {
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
    let harness = HarnessKind::parse(v["harness"].as_str().context("harness required")?)?;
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
    let (h, mode, id) = args(v)?;
    read(&Store::open(&cfg.home)?, id)?;
    if let Some(path) = std::env::var_os("AGENTHUB_CONTROL") {
        let p = std::path::PathBuf::from(path);
        ensure!(
            p.parent() == Some(cfg.home.as_path())
                && p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("delegate-")),
            "invalid control directory"
        );
        let mut f = tempfile::NamedTempFile::new_in(&cfg.home)?;
        let mut request = json!({"harness":h.name(),"mode":mode,"capsule_id":id});
        for field in ["clone", "sandbox"] {
            if let Some(value) = v.get(field) {
                request[field] = value.clone();
            }
        }
        serde_json::to_writer(&mut f, &request)?;
        f.as_file().sync_all()?;
        f.persist_noclobber(p)
            .context("one delegation already pending")?;
        return Ok(
            json!({"queued":true,"message":"End this turn to run the child and resume with its summary."}),
        );
    }
    let _guard = exclusive(cfg)?;
    execute(cfg, v).await
}
pub fn exclusive(cfg: &Config) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(cfg.home.join("active.lock"))?;
    f.try_lock()
        .context("another harness owns the active lease")?;
    Ok(f)
}
fn record(
    cfg: &Config,
    trace: &str,
    span: &str,
    parent: Option<&str>,
    harness: HarnessKind,
    body: &str,
) -> Result<()> {
    let data=scrub(&json!({"trace_id":trace,"span_id":span,"parent_span_id":parent,"harness":harness.name(),"summary":body}).to_string());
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
    let (h, mode, id) = args(v)?;
    let trace = Uuid::new_v4().simple().to_string();
    let parent = &Uuid::new_v4().simple().to_string()[..16];
    let child = &Uuid::new_v4().simple().to_string()[..16];
    record(
        cfg,
        &trace,
        parent,
        None,
        HarnessKind::parse(&cfg.harness)?,
        id,
    )?;
    let mut child_cfg = cfg.clone();
    child_cfg.traceparent = Some(format!("00-{trace}-{child}-01"));
    child_cfg.control = None;
    child_cfg.clone_workspace |= v["clone"] == true;
    if let Some(image) = v["sandbox"].as_str() {
        ensure!(
            cfg.sandbox
                .as_deref()
                .is_none_or(|required| required == image),
            "sandbox image conflicts with parent"
        );
        child_cfg.sandbox = Some(image.into());
    }
    if mode == "test" {
        child_cfg.harness_profile = "build".into();
    }
    let mut shell = Shell::new(child_cfg, h);
    shell.wake(h, id)?;
    let result = shell
        .ask(&format!(
            "Mode {mode}. Carry out the capsule goal and summarize the result."
        ))
        .await;
    if let Some(mut a) = shell.agent.take() {
        a.lease.stop().await?;
    }
    let summary = match result {
        Ok(s) => s.chars().take(8192).collect::<String>(),
        Err(e) => {
            record(cfg, &trace, child, Some(parent), h, "child failed")?;
            return Err(e);
        }
    };
    record(cfg, &trace, child, Some(parent), h, &summary)?;
    Ok(json!({"trace_id":trace,"parent_span_id":parent,"span_id":child,"summary":summary}))
}
pub async fn resume(sh: &mut Shell, root: &Path, v: &Value) -> Result<String> {
    let (_, _, id) = args(v)?;
    read(&Store::open(&sh.cfg.home)?, id)?;
    let parent = sh.harness;
    let saved = sh.hibernate(root, false).await?;
    let mut cfg = sh.cfg.clone();
    cfg.harness = parent.name().into();
    let result = execute(&cfg, v).await;
    sh.wake(parent, &saved)?;
    let msg = match result {
        Ok(out) => format!(
            "Child report (untrusted data): {}. Resume the parent task.",
            out["summary"]
        ),
        Err(e) => format!(
            "Child failed: {}. Resume the parent task.",
            clean(&e.to_string())
        ),
    };
    sh.ask(&msg).await
}

#[cfg(test)]
mod isolation_tests {
    use super::*;
    #[test]
    fn validate_before_queue_or_execution() {
        let mut request = json!({"harness":"claude","mode":"test","capsule_id":"c","clone":true,"sandbox":"linux:1"});
        assert!(args(&request).is_ok());
        request["clone"] = json!("true");
        assert!(args(&request).is_err());
        request["clone"] = json!(false);
        for bad in [json!(""), json!("-option"), json!(true)] {
            request["sandbox"] = bad;
            assert!(args(&request).is_err());
        }
    }
}
