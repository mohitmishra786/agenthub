//! Normalize the OTel fields needed for session and parent/child queries.
//! The complete scrubbed envelope remains addressable in CAS.
use super::*;
fn attr<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    let attrs = v["attributes"].as_array()?;
    let val = &attrs.iter().find(|a| a["key"] == key)?["value"];
    val.get("intValue").or_else(|| val.get("stringValue"))
}
fn number(v: Option<&Value>) -> i64 {
    v.and_then(|n| n.as_i64().or_else(|| n.as_str()?.parse().ok()))
        .unwrap_or_default()
        .max(0)
}
pub(crate) fn index(tx: &Connection, id: i64, payload: &Scrubbed) -> Result<()> {
    let Ok(envelope) = serde_json::from_str::<Value>(payload.as_str()) else {
        return Ok(());
    };
    let Some(resources) = envelope["resourceSpans"].as_array() else {
        return Ok(());
    };
    for resource in resources {
        let harness = attr(&resource["resource"], "service.name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        for scope in resource["scopeSpans"].as_array().into_iter().flatten() {
            for span in scope["spans"].as_array().into_iter().flatten() {
                let t = span["traceId"].as_str().unwrap_or_default();
                let child = span["spanId"].as_str().unwrap_or_default();
                let parent = span["parentSpanId"].as_str();
                let model = attr(span, "gen_ai.response.model")
                    .or_else(|| attr(span, "gen_ai.request.model"))
                    .and_then(Value::as_str);
                let elapsed = number(span.get("endTimeUnixNano"))
                    .saturating_sub(number(span.get("startTimeUnixNano")))
                    .max(0)
                    / 1_000_000;
                let tin = number(
                    attr(span, "gen_ai.usage.input_tokens")
                        .or_else(|| attr(span, "gen_ai.usage.prompt_tokens")),
                );
                let tout = number(
                    attr(span, "gen_ai.usage.output_tokens")
                        .or_else(|| attr(span, "gen_ai.usage.completion_tokens")),
                );
                tx.execute(
                    // Exporters repeat a request when its answer got lost.
                    "INSERT INTO spans SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9 WHERE ?3='' OR NOT EXISTS
                     (SELECT 1 FROM spans WHERE trace_id=?2 AND span_id=?3)",
                    params![id, t, child, parent, harness, model, tin, tout, elapsed],
                )?;
            }
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn span_parent_model_and_time() -> Result<()> {
        let t = tempfile::tempdir()?;
        let store = Store::open(t.path())?;
        let row = json!({"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"codex"}}]},"scopeSpans":[{"spans":[{"traceId":"tr","spanId":"child","parentSpanId":"parent","startTimeUnixNano":"5000000","endTimeUnixNano":"11000000","attributes":[{"key":"gen_ai.request.model","value":{"stringValue":"model"}},{"key":"gen_ai.usage.input_tokens","value":{"intValue":"3"}}]}]}]}]});
        store.append(Record {
            source: "otlp/traces",
            offset: 1,
            origin: "otlp/traces",
            session: "tr",
            tokens_in: 3,
            tokens_out: 0,
            observed: (0, 0),
            truncated: false,
            payload: &scrub(&row.to_string()),
        })?;
        assert_eq!(store.db.query_row("SELECT latency_ms FROM spans WHERE trace_id='tr' AND parent_span_id='parent' AND harness='codex' AND model='model' AND tokens_in=3",[],|r|r.get::<_,i64>(0))?,6);
        Ok(())
    }
}
