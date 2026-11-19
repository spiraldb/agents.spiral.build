//! What sessions came to: the `session` span SWE-chat writes when a session ends.
//!
//! The span's `attributes` hold SWE-chat's verdict on the session (a success score, the user's
//! persona, how many committed lines the agent wrote, the files it touched, and for a few sessions
//! written summaries). Readers get them parsed: the live view a few numbers per session, a
//! session page the whole outcome.

use std::ops::Range;

use anyhow::{Result, anyhow};
use arrow_array::Array;
use serde_json::{Map, Value, json};
use spiral::{Expression, ScanOptions, Table, expr};

use crate::arrow_util::{column, i64_values, read_all, row_ids, strings};
use crate::engine::json_object;
use crate::reads::observed_since;

/// The span SWE-chat writes when a session ends.
fn is_session_span() -> expr::Expr {
    expr::and(
        expr::eq(expr::col("type"), expr::lit("SPAN")),
        expr::eq(expr::col("name"), expr::lit("session")),
    )
}

fn expression(tree: expr::Expr) -> Result<Expression> {
    Expression::try_from(tree).map_err(|error| anyhow!("{error}"))
}

/// A number that SWE-chat may write as a JSON number or as text.
fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    }
}

/// A list SWE-chat writes as JSON text, such as `["a.go", "b.go"]`.
fn list(value: Option<&Value>) -> Vec<String> {
    let parsed = match value {
        Some(Value::String(text)) => serde_json::from_str::<Value>(text).ok(),
        Some(other) => Some(other.clone()),
        None => None,
    };
    match parsed {
        Some(Value::Array(items)) => items.iter().filter_map(|item| text(Some(item))).collect(),
        _ => Vec::new(),
    }
}

/// The few numbers the live view shows per session.
fn brief(attributes: &Map<String, Value>) -> [Value; 3] {
    [
        json!(number(attributes.get("session_success"))),
        json!(text(attributes.get("user_persona"))),
        json!(number(attributes.get("agent_percentage"))),
    ]
}

/// A session's whole outcome, for its page.
pub fn outcome(attributes: &Map<String, Value>, ended_at_ms: Option<i64>) -> Value {
    let get = |name: &str| attributes.get(name);
    json!({
        "endedAt": ended_at_ms,
        "success": number(get("session_success")),
        "persona": text(get("user_persona")),
        "agentShare": number(get("agent_percentage")),
        "agentLines": number(get("agent_lines")),
        "humanLines": number(get("human_added")),
        "committedLines": number(get("total_committed")),
        "files": list(get("files_touched")),
        "branch": text(get("branch")),
        "prompts": number(get("prompt_count")),
        "toolCalls": number(get("tool_call_count")),
        "checkpoints": number(get("checkpoints_count")),
        "intent": text(get("summary_intent")),
        "summary": text(get("summary_outcome")),
        "friction": list(get("summary_friction")),
        "openItems": list(get("summary_open_items")),
        "source": text(get("viewer_url_hf")),
    })
}

/// The outcomes of sessions that ended in `rows` since `since_ms`: per session, when it ended, its
/// success score, the user's persona and the agent's share of the committed lines, as JSON columns.
pub async fn outcomes(table: &Table, rows: Range<u64>, since_ms: i64) -> Result<Value> {
    let scan = table
        .scan(ScanOptions {
            columns: Some(
                ["session_id", "observed_time", "attributes"]
                    .map(str::to_owned)
                    .to_vec(),
            ),
            filter: Some(expression(expr::and(
                observed_since(since_ms)?,
                is_session_span(),
            ))?),
            row_ids: row_ids(rows),
            ..ScanOptions::default()
        })
        .await?;
    let batch = read_all(scan).await?;
    let sessions = strings(column(&batch, "session_id")?.as_ref())?;
    let ended = i64_values(column(&batch, "observed_time")?.as_ref())?;
    let attributes = strings(column(&batch, "attributes")?.as_ref())?;
    let mut columns: [Vec<Value>; 5] = Default::default();
    for (i, ended_ns) in ended.into_iter().enumerate() {
        if !sessions.is_valid(i) {
            continue;
        }
        let parsed = json_object(attributes.is_valid(i).then(|| attributes.value(i)));
        let [success, persona, agent_share] = brief(&parsed);
        columns[0].push(json!(sessions.value(i)));
        columns[1].push(json!(ended_ns.map(|ns| ns / 1_000_000)));
        columns[2].push(success);
        columns[3].push(persona);
        columns[4].push(agent_share);
    }
    let [session_id, ended_at, success, persona, agent_share] = columns;
    Ok(json!({
        "session_id": session_id,
        "ended_at": ended_at,
        "success": success,
        "persona": persona,
        "agent_share": agent_share,
    }))
}

/// The outcome of session `session_id` if it ended in `rows`.
pub async fn session_outcome(
    table: &Table,
    session_id: &str,
    rows: Range<u64>,
) -> Result<Option<Value>> {
    let scan = table
        .scan(ScanOptions {
            columns: Some(["observed_time", "attributes"].map(str::to_owned).to_vec()),
            filter: Some(expression(expr::and(
                expr::eq(expr::col("session_id"), expr::lit(session_id)),
                is_session_span(),
            ))?),
            row_ids: row_ids(rows),
            ..ScanOptions::default()
        })
        .await?;
    let batch = read_all(scan).await?;
    let Some(last) = batch.num_rows().checked_sub(1) else {
        return Ok(None);
    };
    let attributes = strings(column(&batch, "attributes")?.as_ref())?;
    let ended = i64_values(column(&batch, "observed_time")?.as_ref())?;
    let parsed = json_object(attributes.is_valid(last).then(|| attributes.value(last)));
    Ok(Some(outcome(&parsed, ended[last].map(|ns| ns / 1_000_000))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_numbers_text_and_lists_as_swe_chat_writes_them() {
        let attributes = json_object(Some(
            r#"{"session_success": "88.0", "user_persona": "Expert Nitpicker", "agent_percentage": 16.5,
                "files_touched": "[\"a.go\", \"b.go\"]", "summary_friction": "", "summary_intent": " ",
                "branch": "main", "prompt_count": 15}"#,
        ));
        let outcome = outcome(&attributes, Some(42));
        assert_eq!(outcome["success"], json!(88.0));
        assert_eq!(outcome["persona"], json!("Expert Nitpicker"));
        assert_eq!(outcome["agentShare"], json!(16.5));
        assert_eq!(outcome["files"], json!(["a.go", "b.go"]));
        assert_eq!(outcome["friction"], json!([]));
        assert_eq!(outcome["intent"], Value::Null);
        assert_eq!(outcome["prompts"], json!(15.0));
        assert_eq!(outcome["endedAt"], json!(42));
        assert_eq!(
            brief(&attributes),
            [json!(88.0), json!("Expert Nitpicker"), json!(16.5)]
        );
    }
}
