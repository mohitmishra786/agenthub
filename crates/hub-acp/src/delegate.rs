//! Queue nested MCP requests until the parent finishes its current turn.
//! Its MCP process belongs to the parent's group and will also be retired.
use super::*;
use hub_redact::scrub;
use hub_store::Record;
use uuid::Uuid;

fn args(v: &Value) -> Result<(HarnessKind, &str, &str)> {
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
        serde_json::to_writer(
            &mut f,
            &json!({"harness":h.name(),"mode":mode,"capsule_id":id}),
        )?;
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
mod tests {
    use super::*;
    #[tokio::test]
    async fn linked_spans() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::open(dir.path().into())?;
        cfg.native.insert(
            "claude".into(),
            vec![
                "sh".into(),
                "-c".into(),
                r#"echo '{"result":"done"}'"#.into(),
            ],
        );
        let store = Store::open(dir.path())?;
        let id = snapshot(&store, dir.path(), "p", "review", true)?;
        let v = execute(
            &cfg,
            &json!({"harness":"claude","mode":"review","capsule_id":id}),
        )
        .await?;
        assert_eq!(v["summary"], "done");
        assert_ne!(v["span_id"], v["parent_span_id"]);
        assert_eq!(
            store.db.query_row(
                "SELECT count(*) FROM records WHERE session=?",
                [v["trace_id"].as_str().unwrap()],
                |r| r.get::<_, i64>(0)
            )?,
            2
        );
        Ok(())
    }
}
