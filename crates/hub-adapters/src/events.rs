//! What happened in a session: calls of tools with the files they changed, results,
//! token usage and the kind of login. Reads rows before redaction. No text of a
//! prompt, a command or a file leaves this module.
use crate::shell;
use hub_schema::{AuthMode, HarnessKind};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Lines of the new version of a file, or all of it.
pub type Lines = Option<(u32, u32)>;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub path: PathBuf,
    pub lines: Lines,
}
#[derive(Debug, PartialEq)]
pub enum Event {
    Call {
        id: String,
        tool: String,
        /// It only carries other calls, which are reported on their own.
        wrapper: bool,
    },
    Result {
        id: String,
        /// Known when the call has no event of its own.
        tool: Option<String>,
        ok: bool,
        ms: Option<i64>,
    },
    Edits(Vec<Edit>),
    Usage {
        id: String,
        model: String,
        fresh: i64,
        cache_read: i64,
        cache_write: i64,
        output: i64,
    },
    Login(AuthMode),
}
/// What earlier rows of a log say about later ones.
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub cwd: Option<PathBuf>,
    pub model: String,
}

fn text<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| v[*k].as_str())
        .filter(|s| !s.is_empty())
}
fn number(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0).max(0)
}
/// Milliseconds since 1970 of a row, from a number or a time such as
/// 2026-12-29T05:29:24.123Z.
pub fn time(kind: HarnessKind, v: &Value) -> Option<i64> {
    if kind == HarnessKind::OpenCode {
        let time = &v["time"];
        return time["completed"]
            .as_i64()
            .or_else(|| time["created"].as_i64());
    }
    let v = &v["timestamp"];
    v.as_i64().or_else(|| rfc3339(v.as_str()?))
}
/// Seconds since 1970 of a time such as 2026-12-29T05:29:24Z.
pub fn seconds(s: &str) -> Option<i64> {
    rfc3339(s).map(|ms| ms / 1000)
}
fn rfc3339(s: &str) -> Option<i64> {
    let part = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, m, d) = (part(0, 4)?, part(5, 7)?, part(8, 10)?);
    let (y, m) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + d - 1 - 719_468;
    let seconds = days * 86_400 + part(11, 13)? * 3600 + part(14, 16)? * 60 + part(17, 19)?;
    let rest = s.get(19..)?;
    let millis = rest
        .strip_prefix('.')
        .map(|f| {
            f.bytes()
                .take(3)
                .filter(u8::is_ascii_digit)
                .fold((0, 100), |(n, w), b| (n + i64::from(b - b'0') * w, w / 10))
                .0
        })
        .unwrap_or(0);
    rest.ends_with('Z').then_some(seconds * 1000 + millis)
}

/// Edits of a tool of any harness, from its input. Commands are searched for the
/// usual ways to change files.
pub fn edits(tool: &str, input: &Value, cwd: Option<&Path>) -> Vec<Edit> {
    let name = tool.to_ascii_lowercase();
    let name = name.rsplit("__").next().unwrap_or_default();
    let mut found = match name {
        "edit" | "multiedit" | "write" | "notebookedit" | "write_file" | "replace"
        | "create_file" | "str_replace_editor" => {
            text(input, &["file_path", "filePath", "path", "notebook_path"])
                .map(|path| Edit {
                    path: path.into(),
                    lines: None,
                })
                .into_iter()
                .collect()
        }
        "apply_patch" | "patch" => input
            .as_str()
            .or_else(|| text(input, &["patchText", "patch", "input", "diff"]))
            .map(patch)
            .unwrap_or_default(),
        "bash" | "shell" | "local_shell" | "exec_command" | "shell_command"
        | "run_shell_command" | "container.exec" => {
            let dir = text(input, &["workdir", "cwd", "dir_path"]).map(PathBuf::from);
            let command = match &input["command"] {
                Value::Array(words) => words
                    .last()
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                other => other
                    .as_str()
                    .or_else(|| text(input, &["cmd"]))
                    .unwrap_or_default()
                    .to_owned(),
            };
            return shell::edits(&command, dir.as_deref().or(cwd));
        }
        _ => vec![],
    };
    for edit in &mut found {
        absolute(&mut edit.path, cwd);
    }
    found
}
fn absolute(path: &mut PathBuf, cwd: Option<&Path>) {
    if path.is_relative()
        && let Some(cwd) = cwd
    {
        *path = cwd.join(&*path);
    }
}
/// Files and lines in a patch, either a unified diff or one for `apply_patch`.
pub fn patch(text: &str) -> Vec<Edit> {
    let mut found: Vec<Edit> = vec![];
    // Hunks of `apply_patch` have no line numbers, so they mean the whole file.
    let mut add = |path: &str, lines: Lines| {
        let path = path.split('\t').next().unwrap_or(path).trim();
        if path.is_empty() || path == "/dev/null" {
            return;
        }
        let edit = Edit {
            path: path.into(),
            lines,
        };
        if !found.contains(&edit) {
            found.push(edit);
        }
    };
    let (mut old, mut current) = (String::new(), None::<(String, bool)>);
    for line in text.lines() {
        let marker = [
            "*** Add File: ",
            "*** Update File: ",
            "*** Delete File: ",
            "*** Move to: ",
        ]
        .iter()
        .find_map(|m| line.strip_prefix(m));
        if let Some(path) = marker {
            add(path, None);
        } else if let Some(path) = line.strip_prefix("--- ") {
            old = path.trim().to_owned();
        } else if let Some(path) = line.strip_prefix("+++ ") {
            if let Some((path, false)) = current.take() {
                add(&path, None);
            }
            let name = if path.trim() == "/dev/null" {
                &old
            } else {
                path
            };
            let name = name
                .strip_prefix("b/")
                .or_else(|| name.strip_prefix("a/"))
                .unwrap_or(name);
            current = Some((name.to_owned(), false));
        } else if let Some((path, hunks)) = &mut current
            && let Some(lines) = hunk(line)
        {
            *hunks = true;
            add(path, Some(lines));
        }
    }
    if let Some((path, false)) = current {
        add(&path, None);
    }
    found
}
/// New lines of a hunk such as `@@ -10,2 +12,3 @@`.
fn hunk(line: &str) -> Option<(u32, u32)> {
    let new = line.strip_prefix("@@ -")?.split_once(" +")?.1;
    let new = new.split(' ').next()?;
    let (start, count) = new.split_once(',').unwrap_or((new, "1"));
    let (start, count): (u32, u32) = (start.parse().ok()?, count.parse().ok()?);
    let start = start.max(1);
    Some((start, start.saturating_add(count.saturating_sub(1))))
}

/// The events of one row, in order.
pub fn read(kind: HarnessKind, row: &Value, context: &mut Context) -> Vec<Event> {
    match kind {
        HarnessKind::ClaudeCode => claude(row, context),
        HarnessKind::Codex => codex(row, context),
        HarnessKind::OpenCode => opencode(row, context),
        HarnessKind::GeminiCli => gemini(row, context),
    }
}
fn claude(v: &Value, context: &mut Context) -> Vec<Event> {
    let mut events = vec![];
    if let Some(cwd) = text(v, &["cwd"]) {
        context.cwd = Some(cwd.into());
    }
    match v["type"].as_str() {
        Some("api-request-route") => {
            match v["credential"].as_str() {
                Some("login" | "oauth") => events.push(Event::Login(AuthMode::Subscription)),
                Some("unrecorded" | "none") | None => {}
                Some(_) => events.push(Event::Login(AuthMode::Api)),
            }
            return events;
        }
        Some("assistant" | "user") => {}
        _ => return events,
    }
    let message = &v["message"];
    if let (Some(usage), Some(id)) = (message.get("usage"), text(message, &["id"])) {
        let model = text(message, &["model"]).unwrap_or_default();
        // Errors of the program itself look like answers of a model.
        if model != "<synthetic>" {
            events.push(Event::Usage {
                id: format!("claude:{id}"),
                model: model.into(),
                fresh: number(&usage["input_tokens"]),
                cache_read: number(&usage["cache_read_input_tokens"]),
                cache_write: number(&usage["cache_creation_input_tokens"]),
                output: number(&usage["output_tokens"]),
            });
        }
    }
    for part in message["content"].as_array().into_iter().flatten() {
        match part["type"].as_str() {
            Some("tool_use") => {
                let (Some(id), Some(tool)) = (text(part, &["id"]), text(part, &["name"])) else {
                    continue;
                };
                events.push(Event::Call {
                    id: id.into(),
                    tool: tool.into(),
                    wrapper: false,
                });
                // Those of other tools are known once they succeeded.
                if tool == "Bash" {
                    events.push(Event::Edits(edits(
                        tool,
                        &part["input"],
                        context.cwd.as_deref(),
                    )));
                }
            }
            Some("tool_result") => {
                let Some(id) = text(part, &["tool_use_id"]) else {
                    continue;
                };
                let ok = part["is_error"] != true;
                events.push(Event::Result {
                    id: id.into(),
                    tool: None,
                    ok,
                    ms: None,
                });
                if ok {
                    events.push(Event::Edits(claude_result(
                        &v["toolUseResult"],
                        context.cwd.as_deref(),
                    )));
                }
            }
            _ => {}
        }
    }
    events
}
/// Edits in the structured result of `Edit`, `Write` and `NotebookEdit`.
pub fn claude_result(result: &Value, cwd: Option<&Path>) -> Vec<Edit> {
    let changed = result.get("structuredPatch").is_some()
        || result.get("oldString").is_some()
        || result.get("new_source").is_some()
        || matches!(result["type"].as_str(), Some("create" | "update"));
    let Some(path) = text(result, &["filePath", "notebook_path"]).filter(|_| changed) else {
        return vec![];
    };
    let mut path = PathBuf::from(path);
    absolute(&mut path, cwd);
    let mut found: Vec<Edit> = result["structuredPatch"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|h| {
            let start = u32::try_from(h["newStart"].as_u64()?).ok()?.max(1);
            let count = u32::try_from(h["newLines"].as_u64()?).ok()?;
            Some(Edit {
                path: path.clone(),
                lines: Some((start, start.saturating_add(count.saturating_sub(1)))),
            })
        })
        .collect();
    if found.is_empty() {
        found.push(Edit { path, lines: None });
    }
    found
}

fn codex(v: &Value, context: &mut Context) -> Vec<Event> {
    let mut events = vec![];
    let p = &v["payload"];
    let kind = v["type"].as_str().unwrap_or_default();
    if matches!(kind, "session_meta" | "turn_context") {
        if let Some(cwd) = text(p, &["cwd"]) {
            context.cwd = Some(cwd.into());
        }
        if let Some(model) = text(p, &["model"]) {
            context.model = model.into();
        }
        // The provider that `ah` configures for an API account.
        if text(p, &["model_provider"]) == Some("agenthub") {
            events.push(Event::Login(AuthMode::Api));
        }
        return events;
    }
    match (kind, p["type"].as_str().unwrap_or_default()) {
        ("event_msg", "token_count") => {
            if p.pointer("/rate_limits/plan_type")
                .is_some_and(Value::is_string)
            {
                events.push(Event::Login(AuthMode::Subscription));
            }
            if let (Some(last), Some(total)) = (
                p.pointer("/info/last_token_usage"),
                p.pointer("/info/total_token_usage"),
            ) {
                let (read, write) = (
                    number(&last["cached_input_tokens"]),
                    number(&last["cache_write_input_tokens"]),
                );
                events.push(Event::Usage {
                    id: format!("codex:{total}"),
                    model: context.model.clone(),
                    fresh: (number(&last["input_tokens"]) - read - write).max(0),
                    cache_read: read,
                    cache_write: write,
                    output: number(&last["output_tokens"]),
                });
            }
        }
        ("event_msg", "item_completed") => codex_item(p, context, &mut events),
        ("response_item", "function_call" | "custom_tool_call" | "local_shell_call") => {
            let (Some(id), Some(tool)) = (
                text(p, &["call_id", "id"]),
                text(p, &["name"]).or(Some("shell")),
            ) else {
                return events;
            };
            let space = text(p, &["namespace"]).unwrap_or_default();
            let name = match space {
                "" => tool.to_owned(),
                _ if space.ends_with("__") => format!("{space}{tool}"),
                _ => format!("{space}.{tool}"),
            };
            events.push(Event::Call {
                id: id.into(),
                // Newer versions report what these do as items.
                wrapper: name.starts_with("mcp__")
                    || matches!(
                        tool,
                        "exec"
                            | "wait"
                            | "shell"
                            | "exec_command"
                            | "shell_command"
                            | "write_stdin"
                            | "apply_patch"
                    ),
                tool: name,
            });
            let input = match p.get("arguments").or_else(|| p.get("input")) {
                Some(Value::String(s)) if tool != "apply_patch" => {
                    serde_json::from_str(s).unwrap_or_default()
                }
                Some(other) => other.clone(),
                None => p["action"].clone(),
            };
            events.push(Event::Edits(edits(tool, &input, context.cwd.as_deref())));
        }
        ("response_item", "function_call_output" | "custom_tool_call_output") => {
            if let Some(id) = text(p, &["call_id"]) {
                let failed = p["success"] == false
                    || p["output"].as_str().is_some_and(|o| {
                        serde_json::from_str::<Value>(o).is_ok_and(|o| {
                            o.pointer("/metadata/exit_code").is_some_and(|c| *c != 0)
                        })
                    });
                events.push(Event::Result {
                    id: id.into(),
                    tool: None,
                    ok: !failed,
                    ms: None,
                });
            }
        }
        _ => {}
    }
    events
}
fn codex_item(p: &Value, context: &Context, events: &mut Vec<Event>) {
    let item = &p["item"];
    let Some(id) = text(item, &["id"]) else {
        return;
    };
    let tool = match item["type"].as_str() {
        Some("CommandExecution") => "shell".to_owned(),
        Some("FileChange") => "apply_patch".into(),
        Some("McpToolCall") => format!(
            "mcp__{}__{}",
            text(item, &["server"]).unwrap_or("unknown"),
            text(item, &["tool"]).unwrap_or("unknown")
        ),
        Some("ImageView") => "view_image".into(),
        Some("Extension") => text(item, &["kind"]).unwrap_or("extension").into(),
        _ => return,
    };
    let status = item["status"].as_str().unwrap_or("completed");
    let ok = !matches!(status, "failed" | "declined" | "error")
        && item["exit_code"].as_i64().unwrap_or(0) == 0
        && item.pointer("/result/isError") != Some(&Value::Bool(true));
    let elapsed = p["completed_at_ms"]
        .as_i64()
        .zip(p["started_at_ms"].as_i64())
        .map(|(end, start)| (end - start).max(0));
    let duration = item["duration"]["secs"].as_i64().map(|s| {
        s.saturating_mul(1000)
            .saturating_add(number(&item["duration"]["nanos"]) / 1_000_000)
    });
    events.push(Event::Result {
        id: id.into(),
        tool: Some(tool),
        ok,
        ms: duration.or(elapsed),
    });
    if item["type"] == "CommandExecution" {
        let mut input = serde_json::json!({"command": item["command"], "cwd": item["cwd"]});
        if input["cwd"].is_null() {
            input["cwd"] = context.cwd.as_ref().and_then(|c| c.to_str()).into();
        }
        events.push(Event::Edits(edits("shell", &input, context.cwd.as_deref())));
    }
    if ok && let Some(changes) = item["changes"].as_object() {
        let mut found = vec![];
        for (path, change) in changes {
            let mut path = PathBuf::from(path);
            absolute(&mut path, context.cwd.as_deref());
            let hunks: Vec<_> = text(change, &["unified_diff"])
                .unwrap_or_default()
                .lines()
                .filter_map(hunk)
                .collect();
            if hunks.is_empty() {
                found.push(Edit {
                    path: path.clone(),
                    lines: None,
                });
            }
            found.extend(hunks.into_iter().map(|lines| Edit {
                path: path.clone(),
                lines: Some(lines),
            }));
            if let Some(target) = text(change, &["move_path"]) {
                let mut path = PathBuf::from(target);
                absolute(&mut path, context.cwd.as_deref());
                found.push(Edit { path, lines: None });
            }
        }
        events.push(Event::Edits(found));
    }
}

fn opencode(v: &Value, context: &mut Context) -> Vec<Event> {
    let mut events = vec![];
    if let Some(dir) = text(v, &["directory"]).or_else(|| v.pointer("/path/cwd")?.as_str()) {
        context.cwd = Some(dir.into());
    }
    let session = text(v, &["session_id"]).unwrap_or_default();
    if v["type"] == "assistant" || v["role"] == "assistant" {
        let tokens = &v["tokens"];
        if tokens.is_object() {
            let model = &v["model"];
            events.push(Event::Usage {
                id: format!("opencode:{session}:{}", v["time"]["created"]),
                model: text(model, &["id"])
                    .or_else(|| text(v, &["modelID"]))
                    .unwrap_or_default()
                    .into(),
                fresh: number(&tokens["input"]),
                cache_read: number(&tokens["cache"]["read"]),
                cache_write: number(&tokens["cache"]["write"]),
                output: number(&tokens["output"]).saturating_add(number(&tokens["reasoning"])),
            });
        }
    }
    for part in v["content"].as_array().into_iter().flatten() {
        let (Some(id), Some(tool)) = (
            text(part, &["callID", "id"]),
            text(part, &["name", "tool"]).filter(|_| part["type"] == "tool"),
        ) else {
            continue;
        };
        let state = &part["state"];
        let status = state["status"].as_str().unwrap_or_default();
        if !matches!(status, "completed" | "error") {
            continue;
        }
        let time = part.get("time").unwrap_or(&state["time"]);
        let start = time["ran"].as_i64().or_else(|| time["start"].as_i64());
        let end = time["completed"].as_i64().or_else(|| time["end"].as_i64());
        let exit = state.pointer("/metadata/exit").and_then(Value::as_i64);
        events.push(Event::Result {
            id: id.into(),
            tool: Some(tool.into()),
            ok: status == "completed" && exit.unwrap_or(0) == 0,
            ms: end.zip(start).map(|(end, start)| (end - start).max(0)),
        });
        if status == "completed" {
            events.push(Event::Edits(edits(
                tool,
                &state["input"],
                context.cwd.as_deref(),
            )));
        }
    }
    events
}
fn gemini(v: &Value, context: &mut Context) -> Vec<Event> {
    let mut events = vec![];
    if let Some(dir) = v["directories"][0].as_str() {
        context.cwd = Some(dir.into());
    }
    let m = crate::gemini::message(v);
    if let (Some(tokens), Some(id)) = (m.get("tokens").filter(|t| t.is_object()), text(m, &["id"]))
    {
        let read = number(&tokens["cached"]);
        events.push(Event::Usage {
            id: format!("gemini:{id}"),
            model: text(m, &["model"]).unwrap_or_default().into(),
            fresh: (number(&tokens["input"]) - read).max(0),
            cache_read: read,
            cache_write: 0,
            output: number(&tokens["output"]).saturating_add(number(&tokens["thoughts"])),
        });
    }
    for call in m["toolCalls"].as_array().into_iter().flatten() {
        let (Some(id), Some(tool)) = (text(call, &["id"]), text(call, &["name"])) else {
            continue;
        };
        let ok = call["status"] == "success";
        events.push(Event::Result {
            id: id.into(),
            tool: Some(tool.into()),
            ok,
            ms: None,
        });
        if ok {
            let mut found = edits(tool, &call["args"], context.cwd.as_deref());
            let hunks: Vec<_> = call
                .pointer("/resultDisplay/fileDiff")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .lines()
                .filter_map(hunk)
                .collect();
            if let ([edit], false) = (found.as_slice(), hunks.is_empty()) {
                let path = edit.path.clone();
                found = hunks
                    .into_iter()
                    .map(|lines| Edit {
                        path: path.clone(),
                        lines: Some(lines),
                    })
                    .collect();
            }
            events.push(Event::Edits(found));
        }
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn all(kind: HarnessKind, rows: &[Value]) -> Vec<Event> {
        let mut context = Context::default();
        rows.iter()
            .flat_map(|r| read(kind, r, &mut context))
            .filter(|e| *e != Event::Edits(vec![]))
            .collect()
    }
    fn edit(path: &str, lines: Lines) -> Edit {
        Edit {
            path: path.into(),
            lines,
        }
    }
    #[test]
    fn times() {
        assert_eq!(rfc3339("1970-01-01T00:00:01.250Z"), Some(1250));
        assert_eq!(rfc3339("2026-12-29T05:29:24Z"), Some(1_798_522_164_000));
        assert_eq!(rfc3339("today"), None);
    }
    #[test]
    fn claude_edits_count_when_they_succeeded() {
        let call = |id: &str, name: &str, input: Value| json!({"type":"assistant","cwd":"/p","message":{"id":"m","model":"x","usage":{"input_tokens":1,"cache_read_input_tokens":8,"cache_creation_input_tokens":1,"output_tokens":2},"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}});
        let result = |id: &str, error: bool, detail: Value| json!({"type":"user","cwd":"/p","toolUseResult":detail,"message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":error}]}});
        let rows = [
            json!({"type":"api-request-route","credential":"login"}),
            call("a", "Edit", json!({"file_path":"/p/a.rs"})),
            result(
                "a",
                false,
                json!({"filePath":"/p/a.rs","oldString":"x","structuredPatch":[{"oldStart":3,"oldLines":1,"newStart":3,"newLines":2}]}),
            ),
            result("b", true, json!({"filePath":"/p/b.rs","oldString":"x"})),
            // Reading a file changes nothing.
            result("c", false, json!({"type":"text","filePath":"/p/c.rs"})),
            call("d", "Bash", json!({"command":"cd sub && echo x > d.txt"})),
        ];
        let events = all(HarnessKind::ClaudeCode, &rows);
        assert_eq!(events[0], Event::Login(AuthMode::Subscription));
        let edits: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Edits(e) => Some(e.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            edits,
            [
                vec![edit("/p/a.rs", Some((3, 4)))],
                vec![edit("/p/sub/d.txt", None)]
            ]
        );
        assert!(matches!(
            &events[1],
            Event::Usage {
                fresh: 1,
                cache_read: 8,
                cache_write: 1,
                output: 2,
                ..
            }
        ));
    }
    #[test]
    fn codex_items_and_calls() {
        let rows = [
            json!({"type":"turn_context","payload":{"cwd":"/p","model":"gpt"}}),
            json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10},"last_token_usage":{"input_tokens":10,"cached_input_tokens":6,"output_tokens":3}},"rate_limits":{"plan_type":"plus"}}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"c","name":"exec","input":"js"}}),
            json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"i1","command":["/bin/zsh","-lc","sed -i '' s/a/b/ x.rs"],"cwd":"/p/in","exit_code":1,"status":"failed","duration":{"secs":1,"nanos":5000000}}}}),
            json!({"type":"event_msg","payload":{"type":"item_completed","started_at_ms":5,"completed_at_ms":9,"item":{"type":"FileChange","id":"i2","status":"completed","changes":{"/p/y.rs":{"type":"update","unified_diff":"@@ -1,2 +4,3 @@\n+x\n"},"/p/z.rs":{"type":"add","content":"x"}}}}}),
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"p","name":"apply_patch","arguments":"*** Begin Patch\n*** Update File: old.rs\n@@\n*** End Patch"}}),
        ];
        let events = all(HarnessKind::Codex, &rows);
        assert_eq!(events[0], Event::Login(AuthMode::Subscription));
        assert!(
            matches!(&events[1], Event::Usage{model,fresh:4,cache_read:6,output:3,..} if model=="gpt")
        );
        assert!(matches!(&events[2], Event::Call { wrapper: true, .. }));
        assert!(
            matches!(&events[3], Event::Result{ok:false,ms:Some(1005),tool:Some(t),..} if t=="shell")
        );
        assert_eq!(events[4], Event::Edits(vec![edit("/p/in/x.rs", None)]));
        assert!(matches!(
            &events[5],
            Event::Result {
                ok: true,
                ms: Some(4),
                ..
            }
        ));
        assert_eq!(
            events[6],
            Event::Edits(vec![edit("/p/y.rs", Some((4, 6))), edit("/p/z.rs", None)])
        );
        assert_eq!(events[8], Event::Edits(vec![edit("/p/old.rs", None)]));
    }
    #[test]
    fn opencode_and_gemini_tools() {
        let part = |id: &str, name: &str, input: Value, exit: i64| json!({"type":"tool","id":id,"name":name,"state":{"status":"completed","input":input,"metadata":{"exit":exit}},"time":{"created":1,"ran":5,"completed":25}});
        let row = json!({"type":"assistant","session_id":"s","directory":"/p","time":{"created":1,"completed":30},"model":{"id":"m"},"tokens":{"input":2,"output":3,"reasoning":1,"cache":{"read":4,"write":0}},
            "content":[part("1","edit",json!({"path":"a.rs"}),0),part("2","shell",json!({"command":"rm b.rs"}),1)]});
        let events = all(HarnessKind::OpenCode, &[row]);
        assert!(matches!(
            &events[0],
            Event::Usage {
                fresh: 2,
                cache_read: 4,
                output: 4,
                ..
            }
        ));
        assert!(matches!(
            &events[1],
            Event::Result {
                ok: true,
                ms: Some(20),
                ..
            }
        ));
        assert_eq!(events[2], Event::Edits(vec![edit("/p/a.rs", None)]));
        assert!(matches!(&events[3], Event::Result { ok: false, .. }));

        let row = json!({"id":"g","type":"gemini","model":"gm","tokens":{"input":10,"output":2,"cached":7,"thoughts":1},
            "toolCalls":[{"id":"t","name":"replace","status":"success","args":{"file_path":"/p/c.rs"},"resultDisplay":{"fileDiff":"--- a\n+++ b\n@@ -1 +1,2 @@\n"}},
                {"id":"u","name":"write_file","status":"error","args":{"file_path":"/p/d.rs"}}]});
        let events = all(HarnessKind::GeminiCli, &[row]);
        assert!(matches!(
            &events[0],
            Event::Usage {
                fresh: 3,
                cache_read: 7,
                output: 3,
                ..
            }
        ));
        assert_eq!(events[2], Event::Edits(vec![edit("/p/c.rs", Some((1, 2)))]));
        assert_eq!(events.len(), 4);
    }
    #[test]
    fn unified_diffs() {
        let text = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,3 +1,4 @@ fn\n-a\n@@ -9 +10 @@\n--- a/gone\n+++ /dev/null\n@@ -1 +0,0 @@\n--- /dev/null\n+++ b/new name.rs\t2026\n";
        assert_eq!(
            patch(text),
            [
                edit("x", Some((1, 4))),
                edit("x", Some((10, 10))),
                edit("gone", Some((1, 1))),
                edit("new name.rs", None)
            ]
        );
    }
}
