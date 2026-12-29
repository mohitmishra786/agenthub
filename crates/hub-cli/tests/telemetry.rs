//! From the logs of all four harnesses to `telemetry` and `trace_for_files`.
use anyhow::{Result, ensure};
use hub_store::rusqlite::{self, Connection};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

struct Home {
    _dir: tempfile::TempDir,
    path: PathBuf,
}
const SECRET: &str = "sk-ant-api03-notARealKey1234567890abcdef";
const PROSE: &str = "zebra crossing";

/// Milliseconds since 1970, an hour ago, so that the rows count as recent.
fn start() -> i64 {
    hub_store::millis() - 3_600_000
}
fn stamp(ms: i64) -> String {
    let out = Command::new("date")
        .args(["-u", "-r", &(ms / 1000).to_string(), "+%Y-%m-%dT%H:%M:%S"])
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    format!("{}.{:03}Z", text.trim(), ms % 1000)
}
impl Home {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().canonicalize()?;
        // Two repositories, one inside of the other.
        for repo in ["work", "work/deps/inner"] {
            fs::create_dir_all(path.join(repo).join(".git"))?;
            fs::write(path.join(repo).join(".git/HEAD"), "ref: refs/heads/main\n")?;
        }
        Ok(Self { _dir: dir, path })
    }
    fn hub(&self, args: &[&str]) -> Result<Value> {
        let out = Command::new(env!("CARGO_BIN_EXE_hub"))
            .args(args)
            .env_clear()
            .env("HOME", &self.path)
            .env("PATH", "/usr/bin:/bin")
            .env("AGENTHUB_HOME", self.path.join("state"))
            .env("MEMCAGE_STATE_DIR", self.path.join("runtime"))
            .env("MEMCAGE_CACHE_DIR", self.path.join("cache"))
            .current_dir(self.path.join("work"))
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(serde_json::from_slice(&out.stdout).unwrap_or_default())
    }
    fn log(&self, name: &str, rows: &[Value]) -> Result<()> {
        let path = self.path.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        let mut file = fs::File::options().create(true).append(true).open(path)?;
        for row in rows {
            writeln!(file, "{row}")?;
        }
        Ok(())
    }
    fn traces(&self, file: &str) -> Result<Vec<(String, String)>> {
        let db = hub_store::Store::open(&self.path.join("state"))?;
        let scope = self.path.join("work");
        let found = hub_trace::lookup(&db, scope.to_str().unwrap(), file, 1, u32::MAX, None)?;
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let mut found: Vec<_> = found
            .iter()
            .map(|e| (text(&e["origin"]), text(&e["session"])))
            .collect();
        found.sort();
        found.dedup();
        Ok(found)
    }
}
fn claude(home: &Home, t: i64) -> Result<()> {
    let cwd = home.path.join("work");
    let row = |kind: &str, ms: i64, message: Value| json!({"type":kind,"sessionId":"claude-1","cwd":cwd,"timestamp":stamp(t+ms),"message":message});
    let usage = |output: i64| json!({"input_tokens":10,"cache_read_input_tokens":80,"cache_creation_input_tokens":10,"output_tokens":output});
    let mut edited = row(
        "user",
        3000,
        json!({"content":[{"type":"tool_result","tool_use_id":"toolu_edit","content":PROSE}]}),
    );
    edited["toolUseResult"] = json!({"filePath":cwd.join("deps/inner/lib.rs"),"oldString":PROSE,
        "structuredPatch":[{"newStart":5,"newLines":3}]});
    home.log(
        ".claude/projects/p/claude-1.jsonl",
        &[
            json!({"type":"api-request-route","sessionId":"claude-1","credential":"login","provider":"anthropic"}),
            // The blocks of one answer repeat its usage, and the last one is complete.
            row("assistant", 0, json!({"id":"msg_1","model":"model-a","usage":usage(1),
                "content":[{"type":"tool_use","id":"toolu_edit","name":"Edit","input":{"file_path":cwd.join("deps/inner/lib.rs"),"new_string":SECRET}}]})),
            row("assistant", 100, json!({"id":"msg_1","model":"model-a","usage":usage(20),
                "content":[{"type":"tool_use","id":"toolu_bash","name":"Bash","input":{"command":format!("echo '{PROSE}' > shared.txt")}}]})),
            row("user", 1100, json!({"content":[{"type":"tool_result","tool_use_id":"toolu_bash","is_error":true}]})),
            edited,
        ],
    )
}
fn codex(home: &Home, t: i64, part: usize) -> Result<()> {
    let item = |ms: i64, item: Value| json!({"timestamp":stamp(t+ms),"type":"event_msg","payload":{"type":"item_completed","item":item}});
    let head = [
        json!({"timestamp":stamp(t),"type":"session_meta","payload":{"id":"codex-1","cwd":home.path.join("work")}}),
        json!({"timestamp":stamp(t),"type":"turn_context","payload":{"cwd":home.path.join("work"),"model":"model-b"}}),
    ];
    let tail = [
        json!({"timestamp":stamp(t),"type":"response_item","payload":{"type":"custom_tool_call","call_id":"call_1","name":"exec","input":PROSE}}),
        item(
            10,
            json!({"type":"CommandExecution","id":"item_1","command":["sh","-c","touch codex.txt"],"status":"completed","exit_code":0,"duration":{"secs":0,"nanos":40_000_000}}),
        ),
        item(
            20,
            json!({"type":"FileChange","id":"item_2","status":"completed","changes":{"shared.txt":{"type":"update","unified_diff":"@@ -1 +1,2 @@\n+x\n"}}}),
        ),
        json!({"timestamp":stamp(t+30),"type":"event_msg","payload":{"type":"token_count","rate_limits":{"plan_type":"plus"},
            "info":{"total_token_usage":{"input_tokens":100},"last_token_usage":{"input_tokens":100,"cached_input_tokens":75,"output_tokens":5}}}}),
    ];
    let rows = if part == 0 { &head[..] } else { &tail[..] };
    home.log(
        ".codex/sessions/2026/12/29/rollout-2026-12-29-codex-1.jsonl",
        rows,
    )
}
fn opencode(home: &Home, t: i64) -> Result<()> {
    let dir = home.path.join(".local/share/opencode");
    fs::create_dir_all(&dir)?;
    let db = Connection::open(dir.join("opencode.db"))?;
    db.execute_batch(
        "CREATE TABLE session_v2(id TEXT,directory TEXT);
         CREATE TABLE session_message(id TEXT,session_id TEXT,type TEXT,data TEXT,time_updated INTEGER);",
    )?;
    let work = home.path.join("work");
    db.execute(
        "INSERT INTO session_v2 VALUES('open-1',?)",
        [work.to_str().unwrap()],
    )?;
    let data = json!({"model":{"id":"model-c"},"tokens":{"input":5,"output":2,"reasoning":1,"cache":{"read":15,"write":0}},
        "time":{"created":t,"firstToken":t+5,"completed":t+900},
        "content":[{"type":"tool","id":"c1","name":"write","state":{"status":"completed","input":{"path":"shared.txt","content":PROSE}},
            "time":{"created":t,"ran":t+100,"completed":t+130}}]});
    db.execute(
        "INSERT INTO session_message VALUES('m1','open-1','assistant',?,?)",
        rusqlite::params![data.to_string(), t],
    )?;
    Ok(())
}
fn gemini(home: &Home, t: i64) -> Result<()> {
    let row = json!({"sessionId":"gemini-1","id":"g1","type":"gemini","timestamp":stamp(t),"model":"model-d",
        "tokens":{"input":50,"output":4,"cached":30},
        "toolCalls":[{"id":"write_file-1","name":"write_file","status":"success","args":{"file_path":home.path.join("work/shared.txt")}}]});
    home.log(".gemini/tmp/p/chats/session-1.jsonl", &[row])
}

#[test]
fn all_harnesses_in_one_report() -> Result<()> {
    let home = Home::new()?;
    let t = start();
    claude(&home, t)?;
    codex(&home, t, 0)?;
    opencode(&home, t)?;
    gemini(&home, t)?;
    home.hub(&["daemon", "--once"])?;
    // The folder and the model of Codex come from rows of the pass before.
    codex(&home, t, 1)?;
    home.hub(&["daemon", "--once"])?;
    home.hub(&["daemon", "--once"])?;

    let report = || home.hub(&["telemetry", "--json"]);
    let v = report()?;
    assert_eq!(v["sessions"], 4);
    let find = |list: &str, harness: &str| -> Value {
        let rows = v[list].as_array().unwrap();
        rows.iter()
            .find(|r| r["harness"] == harness)
            .unwrap()
            .clone()
    };
    for (harness, model, account, tokens, ratio) in [
        ("claude", "model-a", "subscription", [10, 80, 10, 20], 0.8),
        ("codex", "model-b", "subscription", [25, 75, 0, 5], 0.75),
        ("opencode", "model-c", "unknown", [5, 15, 0, 3], 0.75),
        ("gemini", "model-d", "unknown", [20, 30, 0, 4], 0.6),
    ] {
        let m = find("models", harness);
        assert_eq!(
            (&m["model"], &m["auth_mode"], &m["requests"]),
            (&json!(model), &json!(account), &json!(1)),
            "{m}"
        );
        let found = ["input_fresh", "cache_read", "cache_create", "output"].map(|k| m[k].clone());
        assert_eq!(found, tokens.map(|n| json!(n)), "{harness}");
        assert_eq!(m["cache_hit_ratio"], ratio);
    }
    // The call that carried the two items of Codex is not a third one.
    for (harness, calls, errors, p95) in [
        ("claude", 2, 1, 3000),
        ("codex", 2, 0, 40),
        ("opencode", 1, 0, 30),
    ] {
        let tools = &find("harnesses", harness)["tools"];
        assert_eq!(
            (&tools["calls"], &tools["errors"], &tools["p95_ms"]),
            (&json!(calls), &json!(errors), &json!(p95)),
            "{harness}"
        );
    }
    let only = home.hub(&[
        "--auth",
        "subscription",
        "telemetry",
        "--json",
        "--harness",
        "codex",
    ])?;
    assert_eq!(only["harnesses"].as_array().unwrap().len(), 1);
    assert_eq!(
        home.hub(&["telemetry", "--auth", "api", "--json"])?["sessions"],
        0
    );

    let all = ["claude", "codex", "gemini", "opencode"];
    let sessions = ["claude-1", "codex-1", "gemini-1", "open-1"];
    let expected: Vec<_> = all
        .iter()
        .zip(sessions)
        .map(|(a, b)| (a.to_string(), b.to_owned()))
        .collect();
    assert_eq!(home.traces("shared.txt")?, expected);
    // The file is in another repository than the folder of the session.
    assert_eq!(home.traces("deps/inner/lib.rs")?, expected[..1]);
    assert_eq!(home.traces("codex.txt")?, expected[1..2]);

    // Reading everything again adds nothing, and an empty index comes back.
    home.hub(&["trace", "rebuild"])?;
    assert_eq!(report()?, v);
    let db = Connection::open(home.path.join("state/state.db"))?;
    let edges = |db: &Connection| -> Result<i64> {
        Ok(db.query_row("SELECT count(*) FROM edges", [], |r| r.get(0))?)
    };
    let before = edges(&db)?;
    db.execute_batch(
        "DELETE FROM edges; DELETE FROM tool_calls; DELETE FROM model_usage; DELETE FROM session_info;
         INSERT INTO edges(repo,path,lo,hi,rev,session) VALUES('r','/wrong/[REDACTED].rs',1,1,'v','claude-1')",
    )?;
    home.hub(&["trace", "rebuild"])?;
    assert_eq!((report()?, edges(&db)?), (v.clone(), before));

    // The tables hold names and numbers, and no text.
    for table in [
        "edges",
        "tool_calls",
        "model_usage",
        "session_info",
        "timings",
    ] {
        let mut stmt = db.prepare(&format!("SELECT * FROM {table}"))?;
        let columns = stmt.column_count();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            for i in 0..columns {
                let text = format!("{:?}", row.get_ref(i)?);
                assert!(
                    !text.contains("notARealKey") && !text.contains("zebra"),
                    "{table}"
                );
            }
        }
    }
    Ok(())
}
#[test]
fn rebuild_can_include_sessions_outside_of_the_archive() -> Result<()> {
    let home = Home::new()?;
    claude(&home, start())?;
    home.hub(&["trace", "rebuild"])?;
    assert!(home.traces("shared.txt")?.is_empty());
    home.hub(&["trace", "rebuild", "--days", "1"])?;
    assert_eq!(home.traces("shared.txt")?.len(), 1);
    let v = home.hub(&["telemetry", "--json", "--auth", "subscription"])?;
    assert_eq!(v["sessions"], 1, "{v}");
    // The archive itself is not a part of this.
    let db = hub_store::Store::open(&home.path.join("state"))?;
    assert_eq!(db.stats()?["by_source"], json!([]));
    drop(db);
    let old = Home::new()?;
    claude(&old, start() - 10 * 86_400_000)?;
    old.hub(&["trace", "rebuild", "--days", "7"])?;
    assert!(old.traces("shared.txt")?.is_empty());
    Ok(())
}
#[test]
fn hooks_know_lines_repositories_and_their_own_time() -> Result<()> {
    let home = Home::new()?;
    let work = home.path.join("work/deps/inner");
    fs::remove_dir_all(work.join(".git"))?;
    let git = |args: &[&str]| -> Result<()> {
        let out = Command::new("git").args(args).current_dir(&work).output()?;
        ensure!(out.status.success(), "{out:?}");
        Ok(())
    };
    git(&["init", "-q"])?;
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.org",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "first",
    ])?;
    let event = json!({"session_id":"s1","tool_name":"Edit","cwd":home.path.join("work"),
        "tool_input":{"file_path":work.join("lib.rs")},
        "tool_response":{"filePath":work.join("lib.rs"),"oldString":"a","structuredPatch":[{"newStart":7,"newLines":2}]}});
    let mut child = Command::new(env!("CARGO_BIN_EXE_hub"))
        .args(["hook", "PostToolUse"])
        .env("AGENTHUB_HOME", home.path.join("state"))
        .env_remove("AGENTHUB_RELAY")
        .current_dir(home.path.join("work"))
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(event.to_string().as_bytes())?;
    ensure!(child.wait()?.success());
    home.hub(&["hook", "SessionStart"])?;
    let db = hub_store::Store::open(&home.path.join("state"))?;
    let scope = home.path.join("work");
    let found = hub_trace::lookup(
        &db,
        scope.to_str().unwrap(),
        "deps/inner/lib.rs",
        8,
        8,
        None,
    )?;
    assert_eq!(
        (&found[0]["start"], &found[0]["end"]),
        (&json!(7), &json!(8))
    );
    assert_eq!(found[0]["rev"].as_str().unwrap().len(), 40);
    let v = home.hub(&["telemetry", "--json"])?;
    let names: Vec<_> = v["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| &h["name"])
        .collect();
    assert_eq!(names, ["SessionStart", "PostToolUse"]);
    assert!(v["hooks"][1]["p95_ms"].as_f64().unwrap() > 0.0);
    assert!(Path::new(&home.path.join("state/session-starts.log")).exists());
    Ok(())
}
