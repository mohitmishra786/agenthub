//! Turns rows of logs, and the telemetry of the harnesses, into the tables behind
//! `ah telemetry` and the trace index.
use anyhow::Result;
use hub_adapters::{
    events::{self, Context, Edit, Event},
    signals::{self, Signal},
};
use hub_redact::clean;
use hub_schema::{AgentTraceEdge, AuthMode, HarnessKind};
use hub_store::{Kind, Limits, ModelUsage, Seen, Store, ToolCall, hash, millis};
use hub_trace::{Place, WHOLE};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

/// Calls have identifiers that are unique by themselves, except for short ones.
fn call_key(kind: HarnessKind, session: &str, id: &str) -> String {
    if kind == HarnessKind::ClaudeCode || id.len() >= 16 {
        hash(format!("call:{}:{id}", kind.name()).as_bytes())
    } else {
        hash(format!("call:{}:{session}:{id}", kind.name()).as_bytes())
    }
}
pub(crate) struct Recorder<'a> {
    db: &'a Store,
    kind: HarnessKind,
    pub context: Context,
    /// Folders of files that were already looked up.
    places: HashMap<PathBuf, Option<Place>>,
    projects: HashSet<(String, PathBuf)>,
    pub edges: u64,
    /// Sessions of the current batch, and the time of the latest row.
    seen: HashMap<String, Seen>,
    time: i64,
    /// The log that is being read, and its name in the store.
    pub log: Option<(String, String)>,
}
impl<'a> Recorder<'a> {
    pub fn new(db: &'a Store, kind: HarnessKind) -> Self {
        Self {
            db,
            kind,
            context: Context::default(),
            places: HashMap::new(),
            projects: HashSet::new(),
            edges: 0,
            seen: HashMap::new(),
            time: 0,
            log: None,
        }
    }
    /// Records one row as it was before redaction.
    pub fn row(&mut self, session: &str, row: &Value, blob: &str) -> Result<()> {
        let events = events::read(self.kind, row, &mut self.context);
        let time = events::time(self.kind, row);
        self.events(session, time, events)?;
        self.signals(session, row, Some(blob))
    }
    /// Records what a handoff needs from one row, which may be scrubbed already.
    pub fn signals(&mut self, session: &str, row: &Value, blob: Option<&str>) -> Result<()> {
        let time = events::time(self.kind, row).or_else(|| row["ts"].as_i64());
        let summary = |dir: &PathBuf| {
            let name = dir.file_name().and_then(|n| n.to_str());
            name.is_some_and(|n| n.starts_with(crate::CHECKPOINTS))
        };
        if self.context.cwd.as_ref().is_some_and(summary) {
            return Ok(());
        }
        let found = signals::read(self.kind, row);
        if !found.is_empty() {
            self.project(session)?;
        }
        // Not every row has a time. It is that of the row before.
        self.time = match (time, self.time) {
            (Some(time), _) => time,
            // The first row of this pass only notes a setting.
            (None, 0) if found.is_empty() => return Ok(()),
            (None, 0) => millis(),
            (None, before) => before,
        };
        let ts = self.time;
        let cwd = &self.context.cwd;
        let seen = self.seen.entry(session.into()).or_insert_with(|| Seen {
            cwd: cwd
                .as_ref()
                .and_then(|c| c.to_str())
                .filter(|c| clean(c) == *c)
                .map(Into::into),
            first: ts,
            last: ts,
            ..Default::default()
        });
        (seen.first, seen.last) = (seen.first.min(ts), seen.last.max(ts));
        for (n, signal) in found.into_iter().enumerate() {
            let mut s = hub_store::Signal::new(ts, Kind::Call);
            let key = match signal {
                Signal::Quota(q) => {
                    seen.context = q.context.or(seen.context);
                    if q.five.is_some() || q.week.is_some() {
                        self.db.limits_seen(
                            self.kind.name(),
                            &Limits {
                                five: q.five,
                                five_reset: q.five_reset,
                                week: q.week,
                                week_reset: q.week_reset,
                                ts,
                                limited: None,
                            },
                        )?;
                    }
                    continue;
                }
                Signal::Call { id, tool, input } => {
                    (s.tool, s.body) = (Some(tool), Some(input));
                    format!("call:{id}")
                }
                Signal::Result {
                    id,
                    call,
                    ok,
                    code,
                    error,
                } => {
                    if let Some((tool, input)) = call {
                        (s.tool, s.body) = (Some(tool), Some(input));
                    }
                    (s.ok, s.code, s.detail) = (Some(ok), code, error);
                    format!("call:{id}")
                }
                Signal::Limit(text) => {
                    seen.limited = Some(ts);
                    let limits = Limits {
                        ts,
                        limited: Some(ts),
                        ..Default::default()
                    };
                    self.db.limits_seen(self.kind.name(), &limits)?;
                    (s.kind, s.body) = (Kind::Limit, Some(text));
                    format!("limit:{ts}")
                }
                Signal::Prompt(text) => {
                    s.kind = Kind::Prompt;
                    let key = format!("0:{ts}:{n}:{}", hash(text.as_bytes()));
                    s.body = Some(text);
                    key
                }
                Signal::Reply(text) => {
                    s.kind = Kind::Reply;
                    let key = format!("1:{ts}:{n}:{}", hash(text.as_bytes()));
                    s.body = Some(text);
                    key
                }
                Signal::Recap(text) => {
                    s.kind = Kind::Recap;
                    let key = format!("2:{ts}:{n}");
                    s.body = Some(text);
                    key
                }
            };
            if s.kind != Kind::Call || s.detail.is_some() {
                s.blob = blob.map(Into::into);
            }
            self.db.signal(session, &key, &s)?;
        }
        Ok(())
    }
    /// Notes where a session works, as soon as anything happens in it.
    fn project(&mut self, session: &str) -> Result<()> {
        if let Some(cwd) = self.context.cwd.clone()
            && self.projects.insert((session.into(), cwd.clone()))
        {
            self.db
                .session_project(session, self.kind.name(), &hub_trace::repo(&cwd))?;
        }
        Ok(())
    }
    /// Ends a batch: writes what was seen of its sessions.
    pub fn flush(&mut self) -> Result<()> {
        let log = self.log.as_ref().map(|(p, s)| (p.as_str(), s.as_str()));
        for (id, seen) in self.seen.drain() {
            self.db.seen(&id, self.kind.name(), &seen, log)?;
        }
        Ok(())
    }
    pub fn events(&mut self, session: &str, time: Option<i64>, events: Vec<Event>) -> Result<()> {
        let (kind, origin) = (self.kind, self.kind.name());
        if !events.is_empty() {
            self.project(session)?;
        }
        for event in events {
            match event {
                Event::Call { id, tool, wrapper } => self.db.tool_call(&ToolCall {
                    key: &call_key(kind, session, &id),
                    session,
                    origin,
                    tool: Some(&clean(&tool)),
                    role: wrapper.into(),
                    started: time,
                    ..Default::default()
                })?,
                Event::Result { id, tool, ok, ms } => {
                    // Only Codex reports what a call carried apart from the call.
                    let carried = kind == HarnessKind::Codex && tool.is_some();
                    self.db.tool_call(&ToolCall {
                        key: &call_key(kind, session, &id),
                        session,
                        origin,
                        tool: tool.as_deref().map(clean).as_deref(),
                        role: if carried { 2 } else { 0 },
                        ended: time,
                        ms,
                        ok: Some(ok),
                        ..Default::default()
                    })?;
                }
                Event::Usage {
                    id,
                    model,
                    fresh,
                    cache_read,
                    cache_write,
                    output,
                } => {
                    let key = match kind {
                        HarnessKind::ClaudeCode => id,
                        _ => format!("{session}:{id}"),
                    };
                    self.db.model_usage(&ModelUsage {
                        key: &hash(key.as_bytes()),
                        session,
                        origin,
                        model: &clean(&model),
                        ts: time,
                        fresh,
                        cache_read,
                        cache_write,
                        output,
                    })?;
                }
                Event::Login(mode) => self
                    .db
                    .session_account(session, origin, mode, None, false)?,
                Event::Edits(edits) => {
                    for edit in edits {
                        self.edit(session, time, &edit)?;
                    }
                }
            }
        }
        Ok(())
    }
    fn edit(&mut self, session: &str, time: Option<i64>, edit: &Edit) -> Result<()> {
        let (Some(dir), Some(name)) = (edit.path.parent(), edit.path.file_name()) else {
            return Ok(());
        };
        if !edit.path.is_absolute() {
            return Ok(());
        }
        // Many edits share a folder. The place of one file tells that of its neighbors.
        let marker = Path::new("_");
        if !self.places.contains_key(dir) {
            if self.places.len() >= 4096 {
                self.places.clear();
            }
            self.places
                .insert(dir.into(), hub_trace::locate(&dir.join(marker)));
        }
        let Some(place) = &self.places[dir] else {
            return Ok(());
        };
        // Scratch files say nothing about a project.
        if place.checkout.is_none() && temporary(dir) {
            return Ok(());
        }
        let Some(name) = name.to_str() else {
            return Ok(());
        };
        let folder = place.path.strip_suffix('_').unwrap_or(&place.path);
        let (line_start, line_end) = edit.lines.unwrap_or(WHOLE);
        hub_trace::record(
            self.db,
            &AgentTraceEdge {
                repo_id: place.repo.clone(),
                file_path: format!("{folder}{name}"),
                line_start,
                line_end: line_end.max(line_start),
                vcs_rev: String::new(),
                session_id: session.into(),
            },
            Some(self.kind.name()),
            time,
        )?;
        self.edges += 1;
        Ok(())
    }
}
fn temporary(dir: &Path) -> bool {
    [
        "/tmp",
        "/private/tmp",
        "/var/folders",
        "/private/var/folders",
    ]
    .iter()
    .any(|t| dir.starts_with(t))
}

fn attribute<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
    let value = &v["attributes"]
        .as_array()?
        .iter()
        .find(|a| a["key"] == name)?["value"];
    ["stringValue", "intValue", "doubleValue", "boolValue"]
        .iter()
        .find_map(|k| value.get(*k))
}
fn text<'a>(v: &'a Value, name: &str) -> Option<&'a str> {
    attribute(v, name)?.as_str().filter(|s| !s.is_empty())
}
fn number(v: &Value, name: &str) -> Option<f64> {
    let v = attribute(v, name)?;
    v.as_f64()
        .or_else(|| v.as_str()?.parse().ok())
        .filter(|n| n.is_finite() && *n >= 0.0)
}
/// Reads what only telemetry knows: the account that `ah` selected, the time of a tool
/// without the wait for a permission, and the time of hooks. The rest of a harness is
/// in its log and is not counted again.
pub(crate) fn telemetry(db: &Store, envelope: &Value) -> Result<()> {
    for (resources, scopes, items) in [
        ("resourceSpans", "scopeSpans", "spans"),
        ("resourceLogs", "scopeLogs", "logRecords"),
        ("resourceMetrics", "scopeMetrics", "metrics"),
    ] {
        for resource in envelope[resources].as_array().into_iter().flatten() {
            let source = &resource["resource"];
            let Some(kind) = crate::usage::harness(source) else {
                continue;
            };
            let mode = match text(source, "agenthub.auth_mode") {
                Some("subscription") => Some(AuthMode::Subscription),
                Some("api_key") => Some(AuthMode::Api),
                _ => None,
            };
            let profile = text(source, "agenthub.profile").map(clean);
            let mut seen = HashSet::new();
            for scope in resource[scopes].as_array().into_iter().flatten() {
                for item in scope[items].as_array().into_iter().flatten() {
                    let points = ["sum", "gauge", "histogram"]
                        .iter()
                        .filter_map(|k| item[*k]["dataPoints"].as_array())
                        .flatten();
                    for part in points.chain([item, source]) {
                        let id = ["session.id", "conversation.id"]
                            .iter()
                            .find_map(|k| text(part, k));
                        if let (Some(id), Some(mode)) = (id, mode)
                            && seen.insert(id)
                        {
                            db.session_account(
                                &hub_redact::identity(id),
                                kind.name(),
                                mode,
                                profile.as_deref(),
                                true,
                            )?;
                        }
                    }
                    if kind == HarnessKind::ClaudeCode && items == "logRecords" {
                        claude_event(db, item)?;
                    }
                }
            }
        }
    }
    Ok(())
}
fn claude_event(db: &Store, item: &Value) -> Result<()> {
    match text(item, "event.name") {
        Some("tool_result") => {
            let (Some(id), Some(session), Some(ms)) = (
                text(item, "tool_use_id"),
                text(item, "session.id"),
                number(item, "duration_ms"),
            ) else {
                return Ok(());
            };
            let ok = attribute(item, "success").map(|v| *v == true || v == "true");
            db.tool_call(&ToolCall {
                key: &call_key(HarnessKind::ClaudeCode, "", id),
                session: &hub_redact::identity(session),
                origin: "claude",
                tool: text(item, "tool_name").map(clean).as_deref(),
                ms: Some(ms as i64),
                ok,
                exact: true,
                ..Default::default()
            })
        }
        Some("hook_execution_complete") => {
            let (Some(event), Some(ms)) =
                (text(item, "hook_event"), number(item, "total_duration_ms"))
            else {
                return Ok(());
            };
            if db.count_once(&hash(format!("hook:{item}").as_bytes()))? {
                let failed = ["num_blocking", "num_non_blocking_error"]
                    .iter()
                    .any(|k| number(item, k).is_some_and(|n| n > 0.0));
                db.timing(
                    "harness_hook",
                    &clean(event),
                    Some("claude"),
                    Duration::from_secs_f64(ms.min(1e9) / 1000.0),
                    !failed,
                )?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
