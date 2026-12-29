//! What another agent needs to know about a session: what the user asked, what the agent
//! answered, which commands ran and why some failed, and how much of the limits is used.
//! Bodies of files and long outputs are left out here, so nobody has to filter them later.
use hub_schema::HarnessKind;
use serde_json::Value;

/// How much of the limits of an account is used, as the harness itself reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Quota {
    /// Percent of the limits for five hours and for a week.
    pub five: Option<f64>,
    pub week: Option<f64>,
    /// When these limits start again, in seconds since 1970.
    pub five_reset: Option<i64>,
    pub week_reset: Option<i64>,
    /// Percent of the context window that the session fills.
    pub context: Option<f64>,
}
#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    Prompt(String),
    Reply(String),
    /// A summary that the harness wrote when it compacted the session.
    Recap(String),
    Call {
        id: String,
        tool: String,
        /// The command, or the file or pattern that the tool was given.
        input: String,
    },
    Result {
        id: String,
        /// Known when the call has no row of its own.
        call: Option<(String, String)>,
        ok: bool,
        code: Option<i64>,
        /// Why it failed.
        error: Option<String>,
    },
    /// The account has reached a limit.
    Limit(String),
    Quota(Quota),
}

/// Bytes looked at in one long text. More than is kept, so that a secret at the cut is
/// seen whole before it is masked.
const WINDOW: usize = 16 << 10;
/// Bytes kept of the reason of a failure.
const REASON: usize = 900;

fn text<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| v[*k].as_str())
        .filter(|s| !s.trim().is_empty())
}
fn floor(s: &str, mut at: usize) -> usize {
    at = at.min(s.len());
    while !s.is_char_boundary(at) {
        at -= 1;
    }
    at
}
/// The start of a text, cut at a character.
pub fn head(s: &str, max: usize) -> &str {
    &s[..floor(s, max)]
}
fn tail(s: &str, max: usize) -> &str {
    let mut at = s.len().saturating_sub(max);
    while !s.is_char_boundary(at) {
        at += 1;
    }
    &s[at..]
}
/// Masks secrets and keeps the start and the end of a text.
pub fn keep(s: &str, first: usize, last: usize) -> String {
    let s = s.trim();
    if s.len() <= WINDOW {
        let s = hub_redact::clean(s);
        if s.len() <= first + last + 64 {
            return s;
        }
        return join(&s, head(&s, first), tail(&s, last));
    }
    let (a, b) = (
        hub_redact::clean(head(s, WINDOW)),
        hub_redact::clean(tail(s, WINDOW)),
    );
    join(s, head(&a, first), tail(&b, last))
}
fn join(whole: &str, first: &str, last: &str) -> String {
    let gone = whole.len().saturating_sub(first.len() + last.len());
    let end = if last.is_empty() {
        String::new()
    } else {
        format!("\n{last}")
    };
    format!("{first}\n[... {gone} bytes left out ...]{end}")
}
/// Without the codes that color a terminal.
fn plain(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' if chars.peek() == Some(&'[') => {
                chars.next();
                while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {}
            }
            '\u{1b}' => {
                chars.next();
            }
            // Progress bars draw over their line.
            '\r' if chars.peek() != Some(&'\n') => out.push('\n'),
            c if c.is_control() && c != '\n' && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}
/// The lines of an output that tell why something failed, without secrets.
pub fn reason(output: &str) -> String {
    const MARKS: [&str; 16] = [
        "error",
        "fail",
        "panic",
        "exception",
        "assert",
        "expected",
        "undefined",
        "not found",
        "no such",
        "denied",
        "cannot",
        "can't",
        "invalid",
        "refused",
        "timed out",
        "fatal",
    ];
    let output = plain(output);
    let window = if output.len() > 2 * WINDOW {
        format!("{}\n{}", head(&output, WINDOW), tail(&output, WINDOW))
    } else {
        output
    };
    let window = hub_redact::clean(&window);
    let lines: Vec<&str> = window
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let mut chosen: Vec<usize> = vec![];
    for (n, line) in lines.iter().enumerate() {
        let lower = head(line, 400).to_lowercase();
        // `0 failed` is good news.
        let bad = MARKS.iter().any(|m| lower.contains(m)) && !lower.contains(" 0 failed");
        if bad && chosen.len() < 12 {
            // The next line often says where.
            chosen.push(n);
            chosen.push(n + 1);
        }
    }
    chosen.extend(lines.len().saturating_sub(3)..lines.len());
    chosen.sort_unstable();
    chosen.dedup();
    let mut out = String::new();
    let mut seen = std::collections::HashSet::new();
    for n in chosen.into_iter().filter(|n| *n < lines.len()) {
        let line = head(lines[n], 240);
        if seen.insert(line) && out.len() + line.len() < REASON {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.truncate(out.trim_end().len());
    out
}
/// Whether a command that ended with 0 still failed, as in `cargo test | tail`.
fn hidden_failure(command: &str, output: &str) -> bool {
    let runs = ["test", "build", "check", "clippy", "make", "lint", "tsc"];
    command.contains('|')
        && runs.iter().any(|w| command.contains(w))
        && output.lines().map(str::trim_start).any(|l| {
            l.starts_with("test result: FAILED")
                || l.starts_with("error[E")
                || l.starts_with("error: could not compile")
                || l.starts_with("npm ERR!")
                || l.starts_with("make: ***")
                || l.starts_with("FAILED (")
                || l.starts_with("= ") && l.contains(" failed") && l.ends_with('=')
        })
}
/// What a tool was asked to do, in one line.
fn input(tool: &str, v: &Value) -> String {
    let shell = |v: &Value| match v {
        Value::Array(words) => match words.as_slice() {
            // Mostly `bash -lc command`.
            [.., flag, last] if flag.as_str().is_some_and(|f| f.starts_with('-')) => {
                last.as_str().unwrap_or_default().to_owned()
            }
            words => words
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
        },
        v => v.as_str().unwrap_or_default().to_owned(),
    };
    let found = [&v["command"], &v["cmd"]]
        .into_iter()
        .map(shell)
        .find(|s| !s.is_empty());
    if let Some(command) = found {
        return keep(&command, 500, 100);
    }
    let words = [
        "file_path",
        "filePath",
        "path",
        "notebook_path",
        "pattern",
        "query",
        "url",
        "description",
        "prompt",
    ];
    let found = text(v, &words).or(v.as_str()).unwrap_or_default();
    let limit = if tool == "apply_patch" { 0 } else { 200 };
    hub_redact::clean(head(found, 2 * limit))
        .chars()
        .take(limit)
        .collect()
}

/// The signals of one row. Their texts have no secrets.
pub fn read(kind: HarnessKind, row: &Value) -> Vec<Signal> {
    match kind {
        HarnessKind::ClaudeCode => claude(row),
        HarnessKind::Codex => codex(row),
        HarnessKind::OpenCode => opencode(row),
        HarnessKind::GeminiCli => gemini(row),
    }
}
fn prompt(s: &str) -> Option<Signal> {
    let s = s.trim();
    (!s.is_empty()).then(|| Signal::Prompt(keep(s, 3000, 1000)))
}
fn reply(s: &str) -> Option<Signal> {
    let s = s.trim();
    (!s.is_empty()).then(|| Signal::Reply(keep(s, 1400, 1000)))
}
fn joined(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str().or(p.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn claude(v: &Value) -> Vec<Signal> {
    let mut found = vec![];
    let role = v["type"].as_str().unwrap_or_default();
    if !matches!(role, "user" | "assistant") {
        return found;
    }
    // Subagents write into the session that started them.
    let side = v["isSidechain"] == true;
    let content = &v["message"]["content"];
    if v["isApiErrorMessage"] == true {
        if v["error"] == "rate_limit" || v["apiErrorStatus"] == 429 {
            found.push(Signal::Limit(keep(&joined(content), 200, 0)));
        }
        return found;
    }
    let uuid = v["uuid"].as_str().unwrap_or_default();
    let parts: Vec<&Value> = match content {
        Value::Array(parts) => parts.iter().collect(),
        _ => vec![],
    };
    if role == "assistant" {
        for (n, part) in parts.iter().enumerate() {
            match part["type"].as_str() {
                Some("text") if !side => {
                    found.extend(part["text"].as_str().and_then(reply));
                }
                Some("tool_use") => {
                    let tool = text(part, &["name"]).unwrap_or("tool");
                    found.push(Signal::Call {
                        // Rows have identifiers that redaction leaves alone. There is one
                        // row for each call.
                        id: match uuid {
                            "" => part["id"].as_str().unwrap_or_default().into(),
                            _ if n > 0 && parts[..n].iter().any(|p| p["type"] == "tool_use") => {
                                format!("{uuid}:{n}")
                            }
                            _ => uuid.into(),
                        },
                        tool: hub_redact::clean(tool),
                        input: input(tool, &part["input"]),
                    });
                }
                _ => {}
            }
        }
        return found;
    }
    let mut answered = false;
    for part in parts.iter().filter(|p| p["type"] == "tool_result") {
        answered = true;
        let output = joined(&part["content"]);
        let ok = part["is_error"] != true;
        found.push(Signal::Result {
            id: text(v, &["sourceToolAssistantUUID"])
                .or_else(|| text(part, &["tool_use_id"]))
                .unwrap_or_default()
                .into(),
            call: None,
            ok,
            code: output
                .strip_prefix("Exit code ")
                .and_then(|s| s.split_whitespace().next()?.parse().ok()),
            error: if ok {
                // The command is not in this row. Only these markers are certain.
                hidden_failure("| test", &output).then(|| reason(&output))
            } else {
                Some(reason(&output))
            },
        });
    }
    let machine = v.pointer("/origin/kind").is_some_and(|k| *k != "human");
    if answered || side || machine {
        return found;
    }
    let body = joined(content);
    if v["isCompactSummary"] == true {
        found.push(Signal::Recap(keep(&body, 6000, 2000)));
        return found;
    }
    let body = without_reminders(&body);
    let body = body.trim();
    let notice = [
        "<command-",
        "<local-command",
        "<task-",
        "<bash-",
        "<system-",
        "[Request interrupted",
        "[Image: ",
        "Caveat: ",
    ];
    if v["isMeta"] != true && !notice.iter().any(|n| body.starts_with(n)) {
        found.extend(prompt(body));
    }
    found
}
/// Without what the harness adds to a prompt.
fn without_reminders(s: &str) -> String {
    let (open, close) = ("<system-reminder>", "</system-reminder>");
    let mut out = String::new();
    let mut rest = s;
    while let Some((before, after)) = rest.split_once(open) {
        out.push_str(before);
        rest = after.split_once(close).map_or("", |(_, rest)| rest);
    }
    let text = out + rest;
    if !text.contains("pasted_content") {
        return text;
    }
    // Only the marks go. What was pasted is part of the prompt.
    text.lines()
        .filter(|l| {
            let l = l.trim();
            l != "</pasted_content>" && !(l.starts_with("<pasted_content ") && l.ends_with('>'))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What the program adds to the prompts of a user.
fn injected(s: &str) -> bool {
    let s = s.trim_start();
    [
        "<environment_context>",
        "<user_instructions>",
        "<permissions",
        "<turn_aborted>",
        "<skill>",
        "<apps_instructions>",
        "<recommended_plugins>",
        "<collaboration_mode>",
        "# AGENTS.md instructions",
    ]
    .iter()
    .any(|m| s.starts_with(m))
}
fn codex(v: &Value) -> Vec<Signal> {
    let mut found = vec![];
    let p = &v["payload"];
    match (
        v["type"].as_str().unwrap_or_default(),
        p["type"].as_str().unwrap_or_default(),
    ) {
        ("event_msg", "user_message") => {
            let body = p["message"].as_str().filter(|s| !injected(s));
            found.extend(body.and_then(prompt));
        }
        ("event_msg", "agent_message") => {
            found.extend(p["message"].as_str().and_then(reply));
        }
        ("event_msg", "token_count") => found.extend(codex_quota(p)),
        ("event_msg", "error" | "task_complete") => {
            let error = if p["type"] == "error" { p } else { &p["error"] };
            let info = error["codex_error_info"].to_string();
            if info.contains("usage_limit") || info.contains("rate_limit") {
                let body = text(error, &["message"]).unwrap_or("usage limit reached");
                found.push(Signal::Limit(keep(body, 200, 0)));
            }
        }
        ("event_msg", "item_completed") => found.extend(codex_item(&p["item"])),
        // Older versions report commands only this way.
        ("response_item", "function_call" | "local_shell_call") => {
            let tool = text(p, &["name"]).unwrap_or("shell");
            let args = match p["arguments"].as_str() {
                Some(s) => serde_json::from_str(s).unwrap_or_default(),
                None => p["action"].clone(),
            };
            if matches!(
                tool,
                "shell" | "exec_command" | "shell_command" | "local_shell"
            ) && let Some(id) = text(p, &["call_id", "id"])
            {
                found.push(Signal::Call {
                    id: id.into(),
                    tool: "shell".into(),
                    input: input("shell", &args),
                });
            }
        }
        ("response_item", "function_call_output") => {
            let detail = p["output"]
                .as_str()
                .and_then(|o| serde_json::from_str::<Value>(o).ok());
            if let (Some(id), Some(detail)) = (text(p, &["call_id"]), detail)
                && let Some(code) = detail
                    .pointer("/metadata/exit_code")
                    .and_then(Value::as_i64)
            {
                found.push(Signal::Result {
                    id: id.into(),
                    call: None,
                    ok: code == 0,
                    code: Some(code),
                    error: (code != 0)
                        .then(|| reason(detail["output"].as_str().unwrap_or_default())),
                });
            }
        }
        _ => {}
    }
    found
}
fn codex_quota(p: &Value) -> Option<Signal> {
    let mut q = Quota::default();
    let limits = &p["rate_limits"];
    for window in [&limits["primary"], &limits["secondary"]] {
        let (used, reset) = (
            window["used_percent"].as_f64(),
            window["resets_at"].as_i64(),
        );
        match window["window_minutes"].as_i64() {
            Some(m) if m <= 24 * 60 => (q.five, q.five_reset) = (used, reset),
            Some(_) => (q.week, q.week_reset) = (used, reset),
            None => {}
        }
    }
    let used = p.pointer("/info/last_token_usage/input_tokens");
    let size = p.pointer("/info/model_context_window");
    if let (Some(used), Some(size)) = (used.and_then(Value::as_f64), size.and_then(Value::as_f64))
        && size > 0.0
    {
        q.context = Some((used / size * 100.0).min(100.0));
    }
    (q != Quota::default()).then_some(Signal::Quota(q))
}
fn codex_item(item: &Value) -> Option<Signal> {
    let body = || joined(&item["content"]);
    let id = text(item, &["id"]).unwrap_or_default().to_owned();
    let failed = matches!(
        item["status"].as_str(),
        Some("failed" | "declined" | "error")
    );
    match item["type"].as_str()? {
        "UserMessage" => Some(body())
            .filter(|s| !injected(s))
            .and_then(|s| prompt(&s)),
        "AgentMessage" => reply(&body()),
        "CommandExecution" => {
            let code = item["exit_code"].as_i64();
            let output = item["aggregated_output"].as_str().unwrap_or_default();
            let command = input("shell", item);
            let hidden = hidden_failure(&command, output);
            let ok = !failed && code.unwrap_or(0) == 0;
            Some(Signal::Result {
                id,
                ok,
                code,
                error: (!ok || hidden).then(|| reason(output)),
                call: Some(("shell".into(), command)),
            })
        }
        "FileChange" => {
            let files: Vec<&str> = item["changes"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(path, _)| path.as_str())
                .collect();
            Some(Signal::Result {
                id,
                ok: !failed,
                code: None,
                error: failed.then(|| {
                    let why = ["stderr", "error"];
                    reason(text(item, &why).unwrap_or("the patch was not applied"))
                }),
                call: Some((
                    "apply_patch".into(),
                    hub_redact::clean(head(&files.join(" "), 400)),
                )),
            })
        }
        "McpToolCall" => {
            let failed = failed || item.pointer("/result/isError") == Some(&Value::Bool(true));
            let tool = format!(
                "{}.{}",
                text(item, &["server"]).unwrap_or("mcp"),
                text(item, &["tool"]).unwrap_or("tool")
            );
            Some(Signal::Result {
                id,
                ok: !failed,
                code: None,
                error: failed.then(|| {
                    let result = joined(&item["result"]["content"]);
                    let error = joined(&item["error"]["message"]);
                    reason(if result.is_empty() { &error } else { &result })
                }),
                call: Some((hub_redact::clean(&tool), input("mcp", &item["arguments"]))),
            })
        }
        _ => None,
    }
}

/// Whether the screen of an agent shows that it stopped at a limit. A log says so for
/// certain, so this only has to be right for the messages of the harnesses themselves.
pub fn limit_on_screen(screen: &str) -> bool {
    let starts = [
        "you've",
        "you’ve",
        "you have",
        "your ",
        "usage limit",
        "rate limit",
        "claude usage limit",
        "5-hour limit",
        "weekly limit",
        "error",
        "api error",
        "stream error",
        "429",
        "http 429",
        "too many requests",
        "quota",
        "resource_exhausted",
        "resource exhausted",
    ];
    let marks = |c: char| !c.is_alphanumeric();
    screen.lines().any(|line| {
        let line = line.trim_start_matches(marks).trim_end().to_lowercase();
        let all = |words: &[&str]| words.iter().all(|w| line.contains(w));
        line.len() <= 240
            && starts.iter().any(|s| line.starts_with(s))
            && (all(&["hit your", "limit"])
                || all(&["reached your", "limit"])
                || all(&["limit reached"])
                || all(&["limit exceeded"])
                || all(&["usage limit", "reached"])
                || all(&["429", "too many requests"])
                || all(&["429", "rate"])
                || all(&["exhausted", "quota"])
                || all(&["quota exceeded"])
                || line.starts_with("resource_exhausted"))
    })
}
/// Whether the text of an error says that a limit of the account is reached.
pub fn is_limit(s: &str) -> bool {
    let s = head(s, 4000).to_lowercase();
    [
        "rate_limit",
        "rate limit",
        "usage limit",
        "usage_limit",
        "5-hour limit",
        "weekly limit",
        "quota exceeded",
        "resource_exhausted",
        "too many requests",
    ]
    .iter()
    .any(|m| s.contains(m))
}
fn opencode(v: &Value) -> Vec<Signal> {
    let mut found = vec![];
    let role = text(v, &["type", "role"]).unwrap_or_default();
    if role == "compaction" {
        let body = v["summary"].as_str().filter(|s| !s.trim().is_empty());
        found.extend(body.map(|s| Signal::Recap(keep(s, 6000, 2000))));
        return found;
    }
    let error = &v["error"];
    if error.is_object() {
        let body = text(&error["data"], &["message"])
            .or_else(|| text(error, &["message"]))
            .unwrap_or_default();
        let status = error.pointer("/data/statusCode").and_then(Value::as_i64);
        if status == Some(429) || is_limit(body) {
            found.push(Signal::Limit(keep(body, 200, 0)));
        }
    }
    let parts = v["content"].as_array().or_else(|| v["parts"].as_array());
    let whole = ["text", "content"].iter().find_map(|k| v[*k].as_str());
    match (role, parts) {
        ("user", None) => found.extend(whole.and_then(prompt)),
        (_, None) => {}
        (_, Some(parts)) => {
            if role == "user"
                && let Some(s) = whole
            {
                found.extend(prompt(s));
            }
            for part in parts {
                let body = part["text"].as_str().filter(|_| part["synthetic"] != true);
                match part["type"].as_str() {
                    Some("text") if role == "user" => found.extend(body.and_then(prompt)),
                    Some("text") => found.extend(body.and_then(reply)),
                    Some("tool") => found.extend(opencode_tool(part)),
                    _ => {}
                }
            }
        }
    }
    found
}
fn opencode_tool(part: &Value) -> Option<Signal> {
    let tool = text(part, &["name", "tool"])?;
    let state = &part["state"];
    let status = state["status"].as_str()?;
    if !matches!(status, "completed" | "error") {
        return None;
    }
    let code = state.pointer("/metadata/exit").and_then(Value::as_i64);
    let output = match state["output"].as_str() {
        Some(s) => s.to_owned(),
        None => joined(&state["content"]),
    };
    let command = input(tool, &state["input"]);
    let ok = status == "completed" && code.unwrap_or(0) == 0;
    let hidden = hidden_failure(&command, &output);
    let why = text(state, &["error"])
        .or_else(|| text(&state["error"], &["message"]))
        .unwrap_or(&output);
    Some(Signal::Result {
        id: text(part, &["callID", "id"])?.into(),
        ok,
        code,
        error: (!ok || hidden).then(|| reason(why)),
        call: Some((hub_redact::clean(tool), command)),
    })
}
fn gemini(v: &Value) -> Vec<Signal> {
    let mut found = vec![];
    let m = crate::gemini::message(v);
    let body = joined(&m["content"]);
    match m["type"].as_str().or_else(|| m["role"].as_str()) {
        Some("user") => found.extend(prompt(&body)),
        Some("gemini" | "model" | "assistant") => found.extend(reply(&body)),
        Some("error") if is_limit(&body) => found.push(Signal::Limit(keep(&body, 200, 0))),
        _ => {}
    }
    for call in m["toolCalls"].as_array().into_iter().flatten() {
        let (Some(id), Some(tool)) = (text(call, &["id"]), text(call, &["name"])) else {
            continue;
        };
        let ok = call["status"] == "success";
        let output = text(call, &["resultDisplay"])
            .map(str::to_owned)
            .unwrap_or_else(|| {
                call.pointer("/result/0/functionResponse/response/output")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            });
        found.push(Signal::Result {
            id: id.into(),
            ok,
            code: None,
            error: (!ok).then(|| reason(&output)),
            call: Some((hub_redact::clean(tool), input(tool, &call["args"]))),
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn limits_on_a_screen() {
        for text in [
            "  ⎿  You've hit your 5-hour limit · resets 8:40pm (Asia/Calcutta)",
            "■ You've hit your usage limit. Upgrade to Pro or try again at 3:40 PM.",
            "Claude usage limit reached. Your limit will reset at 5pm",
            "│ API Error: 429 Too Many Requests",
            "✗ RESOURCE_EXHAUSTED: You have exhausted your quota",
            "stream error: rate limit reached for gpt-6",
        ] {
            assert!(limit_on_screen(&format!("work\n{text}\n> ")), "{text}");
        }
        for text in [
            "The proxy returns 429 Too Many Requests when a client is too fast",
            "+    assert!(limit_reached(&a));",
            "I added a test for the rate limit reached case",
            "You have 3 files with a limit",
            "Rate limits are read from the log",
        ] {
            assert!(!limit_on_screen(text), "{text}");
        }
    }
    #[test]
    fn claude_rows() {
        let user = |content: Value, more: Value| {
            let mut v = json!({"type":"user","uuid":"u","message":{"content":content}});
            v.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            read(HarnessKind::ClaudeCode, &v)
        };
        assert_eq!(
            user(
                json!("fix it<system-reminder>x</system-reminder>"),
                json!({})
            ),
            [Signal::Prompt("fix it".into())]
        );
        let pasted = "<pasted_content id=\"a1\">\nfix it\n</pasted_content>\nnow";
        assert_eq!(
            user(json!(pasted), json!({})),
            [Signal::Prompt("fix it\nnow".into())]
        );
        for (content, more) in [
            (json!("hi"), json!({"isMeta":true})),
            (json!("hi"), json!({"isSidechain":true})),
            (json!("hi"), json!({"origin":{"kind":"task-notification"}})),
            (json!("<command-name>/x</command-name>"), json!({})),
            (json!("<system-reminder>only"), json!({})),
        ] {
            assert_eq!(user(content, more), []);
        }
        let call = json!({"type":"assistant","uuid":"a1","message":{"content":[
            {"type":"tool_use","id":"toolu_x","name":"Bash","input":{"command":"cargo test token=abcdef123"}}]}});
        let [Signal::Call { id, input, .. }] = &read(HarnessKind::ClaudeCode, &call)[..] else {
            panic!()
        };
        assert_eq!(id, "a1");
        assert!(input.starts_with("cargo test") && !input.contains("abcdef123"));
        let result = user(
            json!([{"type":"tool_result","tool_use_id":"toolu_x","is_error":true,
                "content":"Exit code 101\nCompiling\nerror[E0308]: mismatched types\n --> src/a.rs:4:2\n   |\n   = note: x\npassword=hunter22"}]),
            json!({"sourceToolAssistantUUID":"a1"}),
        );
        let [
            Signal::Result {
                id,
                ok: false,
                code: Some(101),
                error: Some(error),
                ..
            },
        ] = &result[..]
        else {
            panic!("{result:?}")
        };
        assert_eq!(id, "a1");
        assert!(
            error.contains("E0308") && error.contains("src/a.rs:4:2"),
            "{error}"
        );
        assert!(!error.contains("hunter22"));
        let limit = json!({"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","apiErrorStatus":429,
            "message":{"content":[{"type":"text","text":"You've hit your 5-hour limit"}]}});
        assert!(matches!(
            read(HarnessKind::ClaudeCode, &limit)[..],
            [Signal::Limit(_)]
        ));
        let busy = json!({"type":"assistant","isApiErrorMessage":true,"error":"server_error","message":{"content":[]}});
        assert_eq!(read(HarnessKind::ClaudeCode, &busy), []);
    }
    #[test]
    fn codex_rows() {
        let row = |t: &str, p: Value| read(HarnessKind::Codex, &json!({"type":t,"payload":p}));
        let item = |i: Value| row("event_msg", json!({"type":"item_completed","item":i}));
        assert_eq!(
            item(json!({"type":"UserMessage","content":[{"text":"add a flag"}]})),
            [Signal::Prompt("add a flag".into())]
        );
        assert_eq!(
            item(
                json!({"type":"UserMessage","content":[{"text":"<environment_context>x</environment_context>"}]})
            ),
            []
        );
        let failed = item(
            json!({"type":"CommandExecution","id":"1","command":["bash","-lc","pytest -q"],"status":"failed","exit_code":1,
            "aggregated_output":"collected 3 items\nE   AssertionError: 1 != 2\nFAILED tests/a.py::t"}),
        );
        let [
            Signal::Result {
                ok: false,
                code: Some(1),
                call: Some((_, command)),
                error: Some(e),
                ..
            },
        ] = &failed[..]
        else {
            panic!("{failed:?}")
        };
        assert_eq!(command, "pytest -q");
        assert!(e.contains("AssertionError"));
        // The pipe hides the exit code of the tests.
        let hidden = item(
            json!({"type":"CommandExecution","id":"2","command":["bash","-lc","cargo test | tail -5"],"status":"completed","exit_code":0,
            "aggregated_output":"test result: FAILED. 1 passed; 1 failed"}),
        );
        assert!(matches!(
            &hidden[..],
            [Signal::Result {
                ok: true,
                error: Some(_),
                ..
            }]
        ));
        let quota = row(
            "event_msg",
            json!({"type":"token_count","info":{"last_token_usage":{"input_tokens":50},"model_context_window":200},
            "rate_limits":{"primary":{"used_percent":86.0,"window_minutes":300,"resets_at":7},"secondary":{"used_percent":13.0,"window_minutes":10080,"resets_at":9}}}),
        );
        assert_eq!(
            quota,
            [Signal::Quota(Quota {
                five: Some(86.0),
                five_reset: Some(7),
                week: Some(13.0),
                week_reset: Some(9),
                context: Some(25.0)
            })]
        );
        let limit = row(
            "event_msg",
            json!({"type":"task_complete","error":{"message":"You've hit your usage limit","codex_error_info":"usage_limit_exceeded"}}),
        );
        assert!(matches!(limit[..], [Signal::Limit(_)]));
        let old = row(
            "response_item",
            json!({"type":"function_call_output","call_id":"c","output":"{\"output\":\"boom error\",\"metadata\":{\"exit_code\":2}}"}),
        );
        assert!(matches!(
            old[..],
            [Signal::Result {
                ok: false,
                code: Some(2),
                ..
            }]
        ));
    }
    #[test]
    fn long_texts_keep_their_ends_and_no_secrets() {
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        for at in [0, 2900, 3000, 16_350, 40_000, 63_000, 79_000] {
            let mut s = "word ".repeat(16_000);
            s.insert_str(at - at % 5, &format!("{secret} "));
            let kept = keep(&s, 3000, 1000);
            assert!(kept.len() < 4200 && kept.contains("left out"), "{at}");
            assert!(!kept.contains("ghp_abc") && !kept.contains("0123456789"));
        }
        let long = format!(
            "{}\nerror: token={secret}\n{}",
            "x\n".repeat(50_000),
            "y\n".repeat(9)
        );
        let short = reason(&long);
        assert!(short.contains("error:") && !short.contains("ghp_"));
        assert_eq!(reason("\u{1b}[31merror\u{1b}[0m: no"), "error: no");
        assert!(keep(&"é".repeat(20_000), 3001, 999).contains('é'));
    }
}
