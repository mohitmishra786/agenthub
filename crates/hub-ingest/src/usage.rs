//! Counts tokens in OTLP. The logs of the four known harnesses already count theirs,
//! so their telemetry is only observed, whichever arrives first. For every other
//! service this is the only source.
use anyhow::Result;
use hub_store::{Store, hash};
use serde_json::Value;

/// Input and output tokens.
type Tokens = (i64, i64);
#[derive(Default, Debug, PartialEq)]
pub struct Usage {
    pub counted: Tokens,
    pub observed: Tokens,
}

fn number(v: &Value) -> i64 {
    let n = v.get("intValue").or_else(|| v.get("stringValue"));
    n.and_then(|n| n.as_i64().or_else(|| n.as_str()?.parse().ok()))
        .unwrap_or(0)
        .max(0)
}
/// Adds up the attributes of one span or log record.
fn tokens(v: &Value, harness: bool, sum: &mut Tokens) {
    match v {
        Value::Object(fields) => {
            if let Some(key) = v["key"].as_str() {
                let n = number(&v["value"]);
                match key {
                    "gen_ai.usage.input_tokens" | "gen_ai.usage.prompt_tokens" => {
                        sum.0 = sum.0.saturating_add(n);
                    }
                    "gen_ai.usage.output_tokens" | "gen_ai.usage.completion_tokens" => {
                        sum.1 = sum.1.saturating_add(n);
                    }
                    // Names that Claude Code, Codex and Gemini use in events.
                    "input_tokens"
                    | "input_token_count"
                    | "cache_read_tokens"
                    | "cache_creation_tokens"
                        if harness =>
                    {
                        sum.0 = sum.0.saturating_add(n);
                    }
                    "output_tokens" | "output_token_count" if harness => {
                        sum.1 = sum.1.saturating_add(n);
                    }
                    _ => {}
                }
            }
            for value in fields.values() {
                tokens(value, harness, sum);
            }
        }
        Value::Array(values) => {
            for value in values {
                tokens(value, harness, sum);
            }
        }
        _ => {}
    }
}
/// Whether a service writes logs that the hub reads.
pub(crate) fn is_harness(resource: &Value) -> bool {
    let name = resource["attributes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["key"] == "service.name")
        .and_then(|a| a["value"]["stringValue"].as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    ["claude", "codex", "gemini", "opencode"]
        .iter()
        .any(|harness| {
            name.strip_prefix(harness)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
        })
}
/// Counts each span and each log record once, also when an exporter repeats it. A
/// log record that belongs to a span describes the same request. Metrics are running
/// totals and are never counted.
pub fn count(store: &Store, envelope: &Value) -> Result<Usage> {
    let mut usage = Usage::default();
    for (resources, scopes, items) in [
        ("resourceSpans", "scopeSpans", "spans"),
        ("resourceLogs", "scopeLogs", "logRecords"),
    ] {
        for resource in envelope[resources].as_array().into_iter().flatten() {
            let harness = is_harness(&resource["resource"]);
            for scope in resource[scopes].as_array().into_iter().flatten() {
                for item in scope[items].as_array().into_iter().flatten() {
                    let mut sum = (0, 0);
                    tokens(item, harness, &mut sum);
                    if sum == (0, 0) || !store.count_once(&key(item, harness))? {
                        continue;
                    }
                    let total = if harness {
                        &mut usage.observed
                    } else {
                        &mut usage.counted
                    };
                    total.0 = total.0.saturating_add(sum.0);
                    total.1 = total.1.saturating_add(sum.1);
                }
            }
        }
    }
    Ok(usage)
}
fn key(item: &Value, harness: bool) -> String {
    let id = |name: &str| {
        let id = item[name].as_str().unwrap_or_default().to_ascii_lowercase();
        // All zeros means that there is none.
        id.bytes().any(|b| b != b'0').then_some(id)
    };
    match (id("traceId"), id("spanId")) {
        // Several events of a harness can belong to one span.
        (Some(trace), Some(span)) if !harness || item.get("name").is_some() => {
            hash(format!("otlp:{trace}:{span}").as_bytes())
        }
        _ => hash(format!("otlp:{item}").as_bytes()),
    }
}
