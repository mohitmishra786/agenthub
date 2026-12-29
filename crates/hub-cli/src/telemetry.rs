//! `ah telemetry` summarizes the tables that logs, OTLP and the hub itself fill.
//! Everything comes from the local store and nothing leaves this machine.
use anyhow::{Result, ensure};
use hub_schema::{AuthMode, Config, Harness};
use hub_store::{Store, millis, rusqlite::params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

/// Which sessions a report covers.
pub struct Filter {
    pub days: u32,
    pub harness: Option<String>,
    pub auth: Option<AuthMode>,
}
/// Harness, account and profile of a session.
type Account = (String, Option<String>, Option<String>);

#[derive(Default)]
struct Times(Vec<f64>);
impl Times {
    fn at(&self, part: f64) -> Value {
        // The nearest rank, which is a time that really occurred.
        let rank = (part * self.0.len() as f64).ceil() as usize;
        match self.0.get(rank.saturating_sub(1)) {
            Some(ms) if ms.fract() == 0.0 => json!(*ms as i64),
            Some(ms) => json!((ms * 1000.0).round() / 1000.0),
            None => Value::Null,
        }
    }
    fn report(mut self, into: &mut Value) {
        self.0.sort_by(f64::total_cmp);
        into["p50_ms"] = self.at(0.5);
        into["p95_ms"] = self.at(0.95);
    }
}
#[derive(Default)]
struct Calls {
    calls: i64,
    ok: i64,
    errors: i64,
    times: Times,
}
impl Calls {
    fn add(&mut self, ok: Option<bool>, ms: Option<f64>) {
        self.calls += 1;
        match ok {
            Some(true) => self.ok += 1,
            Some(false) => self.errors += 1,
            None => {}
        }
        self.times.0.extend(ms);
    }
    fn report(self) -> Value {
        let mut v = json!({"calls":self.calls,"ok":self.ok,"errors":self.errors,
            // Refused, interrupted or still running.
            "without_result":self.calls-self.ok-self.errors,
            "success_rate":ratio(self.ok,self.ok+self.errors)});
        self.times.report(&mut v);
        v
    }
}
#[derive(Default)]
struct Tokens {
    requests: i64,
    fresh: i64,
    read: i64,
    write: i64,
    output: i64,
}
impl Tokens {
    fn add(&mut self, t: [i64; 4]) {
        self.requests += 1;
        self.fresh += t[0];
        self.read += t[1];
        self.write += t[2];
        self.output += t[3];
    }
    fn report(&self) -> Value {
        json!({"requests":self.requests,"input_fresh":self.fresh,"cache_read":self.read,
            "cache_create":self.write,"output":self.output,
            "cache_hit_ratio":ratio(self.read,self.fresh+self.read+self.write)})
    }
}
fn ratio(part: i64, all: i64) -> Value {
    if all == 0 {
        return Value::Null;
    }
    json!((part as f64 / all as f64 * 10_000.0).round() / 10_000.0)
}
/// The accounts of sessions. Logs of API sessions often do not name one, so a session
/// in the project and time of exactly one run of `ah` has the account of that run.
fn accounts(db: &Store, since: i64) -> Result<HashMap<String, Account>> {
    let mut stmt = db.db.prepare(
        "WITH active AS (
           SELECT session,origin,min(ts) AS first FROM model_usage WHERE ts>=?1 GROUP BY session
           UNION SELECT session,origin,min(coalesce(started,ended)) FROM tool_calls
             WHERE coalesce(ended,started)>=?1 GROUP BY session),
         span AS (SELECT session,min(origin) AS origin,min(first) AS first FROM active GROUP BY session)
         SELECT span.session,span.origin,i.auth_mode,i.profile,
           (SELECT CASE WHEN count(*)=1 THEN json_array(auth_mode,profile) END FROM runs r
             WHERE r.kind='agent' AND r.name=span.origin AND r.project=i.project
               AND span.first BETWEEN r.started AND coalesce(r.ended,?2))
         FROM span LEFT JOIN session_info i ON i.session=span.session",
    )?;
    let rows = stmt.query_map(params![since, millis()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (session, origin, mut mode, mut profile, run) = row?;
        if mode.is_none()
            && let Some(run) = run
        {
            (mode, profile) = serde_json::from_str(&run)?;
        }
        out.insert(session, (origin, mode, profile));
    }
    Ok(out)
}
fn labels(a: &Account) -> Value {
    let mut v = json!({"harness":a.0,"auth_mode":a.1.as_deref().unwrap_or("unknown")});
    if let Some(profile) = &a.2 {
        v["profile"] = json!(profile);
    }
    v
}
fn merge(mut into: Value, from: Value) -> Value {
    if let (Some(a), Value::Object(b)) = (into.as_object_mut(), from) {
        a.extend(b);
    }
    into
}
pub fn report(cfg: &Config, f: &Filter) -> Result<Value> {
    ensure!(f.days > 0, "--days has to be at least 1");
    if let Some(name) = &f.harness {
        Harness::resolve(cfg, name)?;
    }
    let db = Store::open(&cfg.home)?;
    let since = millis() - i64::from(f.days) * 86_400_000;
    let wanted = |a: &Account| {
        f.harness.as_ref().is_none_or(|h| *h == a.0)
            && f.auth.is_none_or(|m| a.1.as_deref() == Some(m.name()))
    };
    let mut accounts = accounts(&db, since)?;
    accounts.retain(|_, a| wanted(a));

    type Group = (i64, Tokens, Calls);
    let mut groups: BTreeMap<Account, Group> = BTreeMap::new();
    let mut models: BTreeMap<(Account, String), Tokens> = BTreeMap::new();
    let mut tools: BTreeMap<(Account, String), Calls> = BTreeMap::new();
    let mut sessions: HashMap<String, (i64, Tokens, Calls)> = HashMap::new();
    for a in accounts.values() {
        groups.entry(a.clone()).or_default().0 += 1;
    }
    let mut stmt = db.db.prepare(
        "SELECT session,model,ts,fresh,cache_read,cache_write,output FROM model_usage WHERE ts>=?",
    )?;
    let mut rows = stmt.query([since])?;
    while let Some(r) = rows.next()? {
        let session: String = r.get(0)?;
        let Some(account) = accounts.get(&session) else {
            continue;
        };
        let t = [r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?];
        groups.entry(account.clone()).or_default().1.add(t);
        let model: String = r.get(1)?;
        models.entry((account.clone(), model)).or_default().add(t);
        let s = sessions.entry(session).or_default();
        s.0 = s.0.max(r.get(2)?);
        s.1.add(t);
    }
    // A call that carries others counts only where the others are not reported.
    let mut stmt = db.db.prepare(
        "SELECT session,tool,coalesce(ended,started),ms,ok FROM tool_calls t
         WHERE coalesce(ended,started)>=?1 AND tool IS NOT NULL AND (role<>1 OR NOT EXISTS
           (SELECT 1 FROM tool_calls o WHERE o.session=t.session AND o.role=2))",
    )?;
    let mut rows = stmt.query([since])?;
    while let Some(r) = rows.next()? {
        let session: String = r.get(0)?;
        let Some(account) = accounts.get(&session) else {
            continue;
        };
        let (ms, ok): (Option<f64>, Option<bool>) = (r.get(3)?, r.get(4)?);
        groups.entry(account.clone()).or_default().2.add(ok, ms);
        let tool: String = r.get(1)?;
        tools
            .entry((account.clone(), tool))
            .or_default()
            .add(ok, ms);
        let s = sessions.entry(session).or_default();
        s.0 = s.0.max(r.get(2)?);
        s.2.add(ok, ms);
    }
    let mut tools: Vec<_> = tools.into_iter().collect();
    tools.sort_by_key(|(_, c)| std::cmp::Reverse(c.calls));
    let mut latest: Vec<_> = sessions.into_iter().collect();
    latest.sort_by_key(|(id, (ts, ..))| (std::cmp::Reverse(*ts), id.clone()));
    latest.truncate(20);

    let mut out = json!({
        "days":f.days,
        "sessions":accounts.len(),
        "harnesses":groups.into_iter().map(|(a,(sessions,tokens,calls))| {
            let mut v = labels(&a);
            v["sessions"] = json!(sessions);
            v["tokens"] = tokens.report();
            v["tools"] = calls.report();
            v
        }).collect::<Vec<_>>(),
        "models":models.into_iter().map(|((a,model),t)| {
            let mut v = labels(&a);
            v["model"] = json!(model);
            merge(v, t.report())
        }).collect::<Vec<_>>(),
        "tools":tools.into_iter().map(|((a,tool),c)| {
            let mut v = labels(&a);
            v["tool"] = json!(tool);
            merge(v, c.report())
        }).collect::<Vec<_>>(),
        "latest_sessions":latest.into_iter().map(|(id,(ts,tokens,calls))| {
            let mut v = labels(&accounts[&id]);
            v["session"] = json!(id);
            v["last_active"] = json!(ts/1000);
            v["tokens"] = tokens.report();
            v["tools"] = calls.report();
            v
        }).collect::<Vec<_>>(),
        "memory":memory(&db, since, &wanted)?,
    });
    if f.auth.is_none() && f.harness.is_none() {
        for (kind, key) in [
            ("hook", "hooks"),
            ("harness_hook", "hooks_seen_by_harness"),
            ("web", "browser"),
            ("delegate", "delegations"),
        ] {
            let mut list = timings(&db, since, kind)?;
            if kind == "hook" {
                let starts = hub_hook::starts(&cfg.home, since);
                if !starts.is_empty() {
                    let mut calls = Calls::default();
                    starts
                        .into_iter()
                        .for_each(|ms| calls.add(Some(true), Some(ms)));
                    list.insert(0, merge(json!({"name":"SessionStart"}), calls.report()));
                }
            }
            out[key] = json!(list);
        }
        out["otlp"] = otlp(&db, since)?;
    }
    Ok(out)
}
fn timings(db: &Store, since: i64, kind: &str) -> Result<Vec<Value>> {
    let mut groups: BTreeMap<(String, Option<String>), Calls> = BTreeMap::new();
    let mut stmt = db
        .db
        .prepare("SELECT name,detail,ms,ok FROM timings WHERE ts>=? AND kind=?")?;
    let mut rows = stmt.query(params![since, kind])?;
    while let Some(r) = rows.next()? {
        let calls = groups.entry((r.get(0)?, r.get(1)?)).or_default();
        calls.add(Some(r.get(3)?), Some(r.get(2)?));
    }
    Ok(groups
        .into_iter()
        .map(|((name, detail), calls)| {
            let mut v = json!({"name":name});
            if let Some(detail) = detail {
                let key = match kind {
                    "web" => "tier",
                    "delegate" => "mode",
                    _ => "harness",
                };
                v[key] = json!(detail);
            }
            merge(v, calls.report())
        })
        .collect())
}
/// Runs under memcage with their peaks, notices and forced ends.
fn memory(db: &Store, since: i64, wanted: &dyn Fn(&Account) -> bool) -> Result<Vec<Value>> {
    let mut stmt = db.db.prepare(
        "SELECT kind,name,auth_mode,profile,depth>0,count(*),sum(ended IS NULL),max(peak_mb),
           max(hard_mb),coalesce(sum(soft_limits),0),coalesce(sum(pressure_warnings),0),
           sum(coalesce(end,'')='hard_limit'),sum(coalesce(end,'')='critical_pressure'),
           sum(coalesce(end,'')='idle'),sum(coalesce(end,'')='exited' AND coalesce(code,1)<>0),
           sum(coalesce(end,'') IN ('lost','failed')),cast(avg(peak_mb) AS INTEGER)
         FROM runs WHERE coalesce(ended,started)>=? GROUP BY 1,2,3,4,5 ORDER BY 1,2,3,4,5",
    )?;
    let mut rows = stmt.query([since])?;
    let mut out = vec![];
    while let Some(r) = rows.next()? {
        let account: Account = (r.get(1)?, r.get(2)?, r.get(3)?);
        if !wanted(&account) {
            continue;
        }
        let kind: String = r.get(0)?;
        let mut v = if kind == "agent" {
            labels(&account)
        } else {
            json!({"browser":account.0})
        };
        if r.get(4)? {
            v["delegated"] = json!(true);
        }
        for (i, key) in [
            (5, "runs"),
            (6, "running"),
            (7, "peak_mb"),
            (16, "average_peak_mb"),
            (8, "limit_mb"),
            (9, "soft_limit_events"),
            (10, "pressure_warnings"),
            (11, "killed_at_limit"),
            (12, "killed_by_pressure"),
            (13, "ended_idle"),
            (14, "failed_exits"),
            (15, "lost"),
        ] {
            v[key] = json!(r.get::<_, Option<i64>>(i)?);
        }
        out.push(v);
    }
    Ok(out)
}
/// Tokens that arrived as telemetry. Those of the harnesses are in their logs already,
/// so they are shown apart and never added.
fn otlp(db: &Store, since: i64) -> Result<Value> {
    Ok(db.db.query_row(
        "SELECT count(*),coalesce(sum(tin),0),coalesce(sum(tout),0),coalesce(sum(observed_in),0),
           coalesce(sum(observed_out),0),(SELECT n FROM drops)
         FROM records WHERE origin LIKE 'otlp/%' AND ts>=?",
        [since / 1000],
        |r| {
            Ok(json!({"requests_received":r.get::<_,i64>(0)?,
                "other_services":{"input":r.get::<_,i64>(1)?,"output":r.get::<_,i64>(2)?},
                "also_in_logs":{"input":r.get::<_,i64>(3)?,"output":r.get::<_,i64>(4)?},
                "dropped_requests":r.get::<_,i64>(5)?}))
        },
    )?)
}

/// The report as aligned tables.
pub fn text(v: &Value) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Last {} days, {} sessions\n",
        v["days"], v["sessions"]
    ));
    if v["sessions"] == 0 {
        out.push_str(
            "Nothing was recorded. `ah trace rebuild --days N` reads the logs of the agents.\n",
        );
    }
    let tokens = [
        ("requests", "requests"),
        ("fresh", "input_fresh"),
        ("cache read", "cache_read"),
        ("cache new", "cache_create"),
        ("cache hits", "cache_hit_ratio"),
        ("output", "output"),
    ];
    let calls = [
        ("calls", "calls"),
        ("errors", "errors"),
        ("success", "success_rate"),
        ("p50 ms", "p50_ms"),
        ("p95 ms", "p95_ms"),
    ];
    let account = [
        ("harness", "harness"),
        ("account", "auth_mode"),
        ("profile", "profile"),
    ];
    let columns = |parts: &[&[(&'static str, &'static str)]]| parts.concat();
    table(
        &mut out,
        "Models",
        &v["models"],
        &columns(&[&account, &[("model", "model")], &tokens]),
    );
    table(
        &mut out,
        "Tools",
        &v["tools"],
        &columns(&[&account, &[("tool", "tool")], &calls]),
    );
    table(
        &mut out,
        "Memory of supervised programs",
        &v["memory"],
        &columns(&[
            &account,
            &[
                ("browser", "browser"),
                ("delegated", "delegated"),
                ("runs", "runs"),
                ("peak MB", "peak_mb"),
                ("limit MB", "limit_mb"),
                ("soft limit", "soft_limit_events"),
                ("pressure", "pressure_warnings"),
                ("killed at limit", "killed_at_limit"),
                ("killed by pressure", "killed_by_pressure"),
            ],
        ]),
    );
    for (title, key, detail) in [
        ("Hooks", "hooks", "harness"),
        (
            "Hooks as measured by the harness",
            "hooks_seen_by_harness",
            "harness",
        ),
        ("Web tools", "browser", "tier"),
        ("Delegations", "delegations", "mode"),
    ] {
        table(
            &mut out,
            title,
            &v[key],
            &columns(&[&[("name", "name"), (detail, detail)], &calls]),
        );
    }
    out
}
/// Lists handoff capsules.
pub fn capsules(all: &[Value]) {
    if all.is_empty() {
        println!("There are no capsules.");
    }
    for c in all {
        let text = |key: &str| c[key].as_str().unwrap_or_default();
        let hours = (millis() / 1000 - c["timestamp"].as_i64().unwrap_or(0)).max(0) / 3600;
        let age = match hours {
            0..48 => format!("{hours} h"),
            _ => format!("{} d", hours / 24),
        };
        let goal: String = text("goal").replace('\n', " ").chars().take(80).collect();
        println!(
            "{}  {age:>5}  {:<20.20}  {}{goal}",
            &text("id")[..12],
            text("session"),
            if c["partial"] == true {
                "(partial) "
            } else {
                ""
            },
        );
    }
}
fn table(out: &mut String, title: &str, rows: &Value, columns: &[(&str, &str)]) {
    const LIMIT: usize = 25;
    let Some(rows) = rows.as_array().filter(|r| !r.is_empty()) else {
        return;
    };
    let cell = |row: &Value, key: &str| match &row[key] {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) if key.ends_with("_ratio") || key.ends_with("_rate") => {
            format!("{:.1}%", n.as_f64().unwrap_or_default() * 100.0)
        }
        Value::Number(n) if key.ends_with("_ms") => {
            let n = n.as_f64().unwrap_or_default();
            format!("{n:.*}", if n < 100.0 { 1 } else { 0 })
        }
        Value::Bool(true) => "yes".into(),
        other => other.to_string(),
    };
    out.push_str(&format!("\n{title}\n"));
    let shown = &rows[..rows.len().min(LIMIT)];
    let mut lines = vec![String::new(); shown.len() + 1];
    for (name, key) in columns {
        let cells: Vec<_> = shown.iter().map(|r| cell(r, key)).collect();
        // A column without values says nothing.
        if cells.iter().all(String::is_empty) {
            continue;
        }
        let number = shown.iter().any(|r| r[*key].is_number());
        let width = cells.iter().map(|c| c.chars().count()).max().unwrap_or(0);
        let width = width.max(name.len());
        for (line, cell) in lines
            .iter_mut()
            .zip(std::iter::once(&name.to_string()).chain(&cells))
        {
            if number {
                line.push_str(&format!("{cell:>width$}  "));
            } else {
                line.push_str(&format!("{cell:<width$}  "));
            }
        }
    }
    for line in lines {
        out.push_str(&format!("  {}\n", line.trim_end()));
    }
    if rows.len() > LIMIT {
        out.push_str(&format!("  and {} more with --json\n", rows.len() - LIMIT));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nearest_rank() {
        let mut v = json!({});
        Times((1..=20).map(f64::from).collect()).report(&mut v);
        assert_eq!((&v["p50_ms"], &v["p95_ms"]), (&json!(10), &json!(19)));
        Times(vec![2.5]).report(&mut v);
        assert_eq!(v["p95_ms"], 2.5);
        Times(vec![]).report(&mut v);
        assert_eq!(v["p50_ms"], Value::Null);
    }
}
