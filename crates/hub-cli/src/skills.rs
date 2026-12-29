//! `ah skills list` shows which skills the agents see.
use anyhow::Result;
use hub_acp::servers::short;
use hub_schema::Config;
use serde_json::Value;
use std::path::Path;

pub fn list(cfg: &Config, json: bool) -> Result<()> {
    let v = hub_capsule::skills::list(cfg, &std::env::current_dir()?)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        print!("{}", text(&v));
    }
    Ok(())
}
pub fn text(v: &Value) -> String {
    let mut out = String::new();
    let rows = v["skills"].as_array().map_or(&[][..], Vec::as_slice);
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let place = |v: &Value| short(Path::new(&text(v)));
    let agents = |v: &Value| {
        let names = v["agents"].as_array().into_iter().flatten();
        names.map(text).collect::<Vec<_>>().join(", ")
    };
    let mut last = String::new();
    for row in rows {
        let folder = format!("{} ({})", place(&row["folder"]), agents(row));
        if folder != last {
            out.push_str(&format!("{folder}\n"));
            last = folder;
        }
        let mut line = format!("  {}", text(&row["name"]));
        if row["target"].is_string() {
            line.push_str(&format!(" -> {}", place(&row["target"])));
        }
        if row["state"] != "ready" {
            line.push_str(&format!(
                "  {}: {}",
                text(&row["state"]),
                text(&row["reason"])
            ));
        }
        out.push_str(&format!("{line}\n"));
    }
    if rows.is_empty() {
        out.push_str(
            "No skills found. Put them into ~/.agents/skills to share them with all agents.\n",
        );
    } else {
        out.push_str("Agents can read skills in the sandbox and cannot change them.\n");
    }
    out
}
