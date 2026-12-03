//! The OpenTelemetry log records coding agents export, as `events` rows (see `events`).
//!
//! Claude Code, Codex and Gemini CLI each send one log record per event, named by an `event.name`
//! attribute (`tool_result`, `codex.tool_result`, `gemini_cli.tool_call`, ...) and keyed by the
//! agent run (`session.id`, or Codex's `conversation.id`). Each counts tokens its own way; the
//! mapping below brings them to one: input without cached input, output with reasoning. Records
//! that only stream a response's progress (Codex's `sse_event`s before `response.completed`)
//! carry nothing a reader shows and are left out.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use arrow_array::{
    ArrayRef, BooleanArray, Float64Array, Int64Array, RecordBatch, StringArray,
    TimestampNanosecondArray,
};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value as Any;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::events::{
    API_ERROR, API_REQUEST, COMPACTION, OTHER, PROMPT, RESPONSE, TOOL_RESULT, agent_id, schema,
};

/// The prefixes agents put before an event's name.
const NAME_PREFIXES: [&str; 3] = ["claude_code.", "codex.", "gemini_cli."];
/// What agents send in place of text they keep back.
const REDACTED: &str = "[REDACTED]";

/// One `events` row, before it becomes columns.
#[derive(Default)]
struct Row {
    event_time: Option<i64>,
    duration_ms: Option<i64>,
    agent: Option<String>,
    agent_version: Option<String>,
    agent_type: Option<String>,
    session_id: Option<String>,
    parent_session_id: Option<String>,
    root_session_id: Option<String>,
    prompt_id: Option<String>,
    sequence: Option<i64>,
    event_id: Option<String>,
    trace_id: Option<String>,
    span_id: Option<String>,
    kind: &'static str,
    event_name: Option<String>,
    tool_name: Option<String>,
    tool_call_id: Option<String>,
    tool_decision: Option<String>,
    tool_failed: Option<bool>,
    tool_input: Option<String>,
    tool_output: Option<String>,
    model: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    cost_usd: Option<f64>,
    prompt_text: Option<String>,
    response_text: Option<String>,
    user_id: Option<String>,
    organization_id: Option<String>,
    repo: Option<String>,
    terminal: Option<String>,
    file_path: Option<String>,
    attributes: String,
    resource: String,
}

/// A record's attributes, then its resource's, by key.
struct Attributes<'a> {
    record: HashMap<&'a str, &'a AnyValue>,
    resource: HashMap<&'a str, &'a AnyValue>,
}

impl Attributes<'_> {
    fn get(&self, keys: &[&str]) -> Option<&AnyValue> {
        keys.iter()
            .find_map(|key| self.record.get(key).or_else(|| self.resource.get(key)))
            .copied()
    }

    fn text(&self, keys: &[&str]) -> Option<String> {
        self.get(keys)
            .and_then(text)
            .filter(|text| !text.is_empty())
    }

    fn int(&self, keys: &[&str]) -> Option<i64> {
        self.get(keys).and_then(int)
    }
}

/// The log records of `request`, received at `received_ns`, as `events` rows of batch
/// `batch_seq`.
pub fn rows(
    request: &ExportLogsServiceRequest,
    batch_seq: i64,
    received_ns: i64,
) -> Result<RecordBatch> {
    let mut rows = Vec::new();
    for resource_logs in &request.resource_logs {
        let resource_attributes = resource_logs
            .resource
            .as_ref()
            .map_or(&[][..], |resource| &resource.attributes[..]);
        for scope_logs in &resource_logs.scope_logs {
            for record in &scope_logs.log_records {
                if let Some(row) = row(record, resource_attributes) {
                    rows.push(row);
                }
            }
        }
    }
    columns(&rows, batch_seq, received_ns)
}

/// `pairs` by key.
fn by_key(pairs: &[KeyValue]) -> HashMap<&str, &AnyValue> {
    pairs
        .iter()
        .filter_map(|pair| Some((pair.key.as_str(), pair.value.as_ref()?)))
        .collect()
}

/// `record` as a row, or none when it only streams a response's progress.
fn row(record: &LogRecord, resource: &[KeyValue]) -> Option<Row> {
    let attributes = Attributes {
        record: by_key(&record.attributes),
        resource: by_key(resource),
    };
    let name = attributes
        .text(&["event.name"])
        .or_else(|| Some(record.event_name.clone()).filter(|name| !name.is_empty()))
        .or_else(|| record.body.as_ref().and_then(text));
    let base = name.as_deref().map(base_name).unwrap_or_default();
    let stream_kind = attributes.text(&["event.kind"]);
    if base == "sse_event" && stream_kind.as_deref() != Some("response.completed") {
        return None;
    }
    let kind = kind_of(base);

    let mut row = Row {
        kind,
        event_name: name.clone(),
        agent: attributes
            .text(&["service.name"])
            .as_deref()
            .and_then(agent_id),
        agent_version: attributes.text(&["app.version", "service.version"]),
        agent_type: attributes.text(&["agent_type", "agent.type", "agent_name"]),
        prompt_id: attributes.text(&["prompt.id", "prompt_id", "turn.id"]),
        sequence: attributes.int(&["event.sequence", "tool_result_seq"]),
        event_id: attributes
            .text(&["message.uuid", "event.id"])
            .or_else(|| Some(Uuid::new_v4().to_string())),
        trace_id: hex(&record.trace_id),
        span_id: hex(&record.span_id),
        event_time: attributes
            .text(&["event.timestamp"])
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
            .and_then(|at| at.timestamp_nanos_opt())
            .or_else(|| nanos(record.time_unix_nano))
            .or_else(|| nanos(record.observed_time_unix_nano)),
        duration_ms: attributes.int(&["duration_ms"]),
        model: attributes.text(&["model", "gen_ai.request.model"]),
        user_id: attributes.text(&["user.id", "user.account_uuid", "user.account_id"]),
        organization_id: attributes.text(&["organization.id"]),
        repo: attributes.text(&["vcs.repository.url.full"]),
        terminal: attributes.text(&["terminal.type"]),
        attributes: json_object(&record.attributes, record.body.as_ref()),
        resource: json_object(resource, None),
        ..Row::default()
    };
    sessions(&mut row, &attributes);
    match kind {
        PROMPT => {
            row.prompt_text = attributes
                .text(&["prompt", "prompt_text"])
                .filter(|p| p != REDACTED)
        }
        RESPONSE => row.response_text = attributes.text(&["response"]).filter(|r| r != REDACTED),
        TOOL_RESULT => {
            row.tool_name = attributes.text(&["tool_name", "function_name", "gen_ai.tool.name"]);
            row.tool_call_id = attributes.text(&[
                "tool_use_id",
                "call_id",
                "gen_ai.tool.call.id",
                "gen_ai.tool.call_id",
            ]);
            row.tool_decision = attributes.text(&["decision"]);
            row.tool_failed = attributes
                .get(&["success"])
                .and_then(boolean)
                .map(|success| !success);
            row.tool_input = attributes.text(&[
                "tool_input",
                "tool_parameters",
                "arguments",
                "function_args",
            ]);
            row.tool_output = attributes.text(&["output", "tool_output"]);
            row.file_path = row.tool_input.as_deref().and_then(file_path);
        }
        API_REQUEST => usage(&mut row, base, &attributes),
        _ => {}
    }
    if base == "tool_decision" {
        row.tool_name = attributes.text(&["tool_name"]);
        row.tool_decision = attributes.text(&["decision"]);
    }
    Some(row)
}

/// The run a record belongs to. Claude Code and Gemini CLI name a subagent's records by the
/// parent's session and the subagent's `agent_id`: the subagent's run becomes the session
/// `<session>:<agent_id>`, as the replay names subagents. Codex gives each subagent a conversation
/// of its own, and names the parent's on some records.
fn sessions(row: &mut Row, attributes: &Attributes<'_>) {
    let Some(session) =
        attributes.text(&["session.id", "conversation.id", "gen_ai.conversation.id"])
    else {
        return;
    };
    match attributes.text(&["agent_id"]) {
        Some(agent) => {
            row.session_id = Some(format!("{session}:{agent}"));
            row.parent_session_id = Some(
                attributes
                    .text(&["parent_agent_id"])
                    .map_or_else(|| session.clone(), |parent| format!("{session}:{parent}")),
            );
            row.root_session_id = Some(session);
        }
        None => {
            row.parent_session_id = attributes.text(&["parent.conversation.id"]);
            row.root_session_id = Some(
                attributes
                    .text(&["root.conversation.id"])
                    .or_else(|| row.parent_session_id.clone())
                    .unwrap_or_else(|| session.clone()),
            );
            row.session_id = Some(session);
        }
    }
}

/// A model request's usage, counted the `events` way: input without cached input, output with
/// reasoning. Anthropic reports input that way already; OpenAI includes cached input in its input
/// count, and Gemini also counts its thoughts apart from its output.
fn usage(row: &mut Row, base: &str, attributes: &Attributes<'_>) {
    match base {
        "sse_event" => {
            let cached = attributes.int(&["cached_token_count"]);
            row.input_tokens = attributes
                .int(&["input_token_count"])
                .map(|input| input - cached.unwrap_or(0));
            row.output_tokens = attributes.int(&["output_token_count"]);
            row.cache_read_tokens = cached;
            row.cache_write_tokens = attributes.int(&["cache_write_token_count"]);
            row.reasoning_tokens = attributes.int(&["reasoning_token_count"]);
        }
        "api_response" => {
            let cached = attributes.int(&["cached_content_token_count"]);
            let thoughts = attributes.int(&["thoughts_token_count"]);
            row.input_tokens = attributes
                .int(&["input_token_count"])
                .map(|input| input - cached.unwrap_or(0));
            row.output_tokens = attributes
                .int(&["output_token_count"])
                .map(|output| output + thoughts.unwrap_or(0));
            row.cache_read_tokens = cached;
            row.reasoning_tokens = thoughts;
        }
        _ => {
            row.input_tokens = attributes.int(&["input_tokens", "gen_ai.usage.input_tokens"]);
            row.output_tokens = attributes.int(&["output_tokens", "gen_ai.usage.output_tokens"]);
            row.cache_read_tokens =
                attributes.int(&["cache_read_tokens", "gen_ai.usage.cache_read.input_tokens"]);
            row.cache_write_tokens = attributes.int(&[
                "cache_creation_tokens",
                "gen_ai.usage.cache_write.input_tokens",
            ]);
            row.cost_usd = attributes.get(&["cost_usd"]).and_then(float);
        }
    }
}

/// An event's name without the agent's prefix.
fn base_name(name: &str) -> &str {
    NAME_PREFIXES
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .unwrap_or(name)
}

/// What an event named `base` records, as one of the `events` kinds.
fn kind_of(base: &str) -> &'static str {
    match base {
        "user_prompt" => PROMPT,
        "assistant_response" | "agent_response" => RESPONSE,
        // Each agent reports a tool call once it returned, with its input and how it went.
        "tool_result" | "tool_call" => TOOL_RESULT,
        "api_request" | "sse_event" | "api_response" => API_REQUEST,
        "api_error" => API_ERROR,
        "compaction" => COMPACTION,
        _ => OTHER,
    }
}

/// The rows as `events` columns.
fn columns(rows: &[Row], batch_seq: i64, received_ns: i64) -> Result<RecordBatch> {
    let count = rows.len();
    let text = |f: fn(&Row) -> Option<&str>| -> ArrayRef {
        Arc::new(rows.iter().map(f).collect::<StringArray>())
    };
    let int = |f: fn(&Row) -> Option<i64>| -> ArrayRef {
        Arc::new(rows.iter().map(f).collect::<Int64Array>())
    };
    let mut by_name: HashMap<&str, ArrayRef> = HashMap::from([
        (
            "observed_time",
            Arc::new(TimestampNanosecondArray::from(vec![received_ns; count])) as ArrayRef,
        ),
        (
            "event_time",
            Arc::new(
                rows.iter()
                    .map(|r| r.event_time)
                    .collect::<TimestampNanosecondArray>(),
            ),
        ),
        ("duration_ms", int(|r| r.duration_ms)),
        ("agent", text(|r| r.agent.as_deref())),
        ("agent_version", text(|r| r.agent_version.as_deref())),
        ("agent_type", text(|r| r.agent_type.as_deref())),
        ("session_id", text(|r| r.session_id.as_deref())),
        (
            "parent_session_id",
            text(|r| r.parent_session_id.as_deref()),
        ),
        ("root_session_id", text(|r| r.root_session_id.as_deref())),
        ("prompt_id", text(|r| r.prompt_id.as_deref())),
        ("sequence", int(|r| r.sequence)),
        ("event_id", text(|r| r.event_id.as_deref())),
        ("trace_id", text(|r| r.trace_id.as_deref())),
        ("span_id", text(|r| r.span_id.as_deref())),
        ("parent_span_id", Arc::new(StringArray::new_null(count))),
        ("kind", text(|r| Some(r.kind))),
        ("event_name", text(|r| r.event_name.as_deref())),
        ("tool_name", text(|r| r.tool_name.as_deref())),
        ("tool_call_id", text(|r| r.tool_call_id.as_deref())),
        ("tool_decision", text(|r| r.tool_decision.as_deref())),
        (
            "tool_failed",
            Arc::new(rows.iter().map(|r| r.tool_failed).collect::<BooleanArray>()),
        ),
        ("tool_input", text(|r| r.tool_input.as_deref())),
        ("tool_output", text(|r| r.tool_output.as_deref())),
        ("model", text(|r| r.model.as_deref())),
        ("input_tokens", int(|r| r.input_tokens)),
        ("output_tokens", int(|r| r.output_tokens)),
        ("cache_read_tokens", int(|r| r.cache_read_tokens)),
        ("cache_write_tokens", int(|r| r.cache_write_tokens)),
        ("reasoning_tokens", int(|r| r.reasoning_tokens)),
        (
            "cost_usd",
            Arc::new(rows.iter().map(|r| r.cost_usd).collect::<Float64Array>()),
        ),
        ("prompt_text", text(|r| r.prompt_text.as_deref())),
        ("response_text", text(|r| r.response_text.as_deref())),
        ("user_id", text(|r| r.user_id.as_deref())),
        ("organization_id", text(|r| r.organization_id.as_deref())),
        ("repo", text(|r| r.repo.as_deref())),
        ("terminal", text(|r| r.terminal.as_deref())),
        ("ai_title", Arc::new(StringArray::new_null(count))),
        ("bash_category", Arc::new(StringArray::new_null(count))),
        ("prompt_intent", Arc::new(StringArray::new_null(count))),
        ("prompt_pushback", Arc::new(StringArray::new_null(count))),
        ("file_path", text(|r| r.file_path.as_deref())),
        ("attributes", text(|r| Some(r.attributes.as_str()))),
        ("resource", text(|r| Some(r.resource.as_str()))),
        (
            "batch_seq",
            Arc::new(Int64Array::from(vec![batch_seq; count])),
        ),
        ("replay_pass", Arc::new(Int64Array::from(vec![0; count]))),
        ("source_session_id", Arc::new(StringArray::new_null(count))),
    ]);
    let schema = schema();
    let columns = schema
        .fields()
        .iter()
        .map(|field| {
            by_name
                .remove(field.name().as_str())
                .ok_or_else(|| anyhow::anyhow!("no column {} for the events schema", field.name()))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(RecordBatch::try_new(schema, columns)?)
}

/// A value as text: strings as they are, other scalars as they print, containers as JSON.
fn text(value: &AnyValue) -> Option<String> {
    Some(match value.value.as_ref()? {
        Any::StringValue(text) => text.clone(),
        Any::BoolValue(flag) => flag.to_string(),
        Any::IntValue(number) => number.to_string(),
        Any::DoubleValue(number) => number.to_string(),
        other => json_value(other).to_string(),
    })
}

/// A value as an integer: Codex sends some counts as strings.
fn int(value: &AnyValue) -> Option<i64> {
    match value.value.as_ref()? {
        Any::IntValue(number) => Some(*number),
        Any::DoubleValue(number) if number.is_finite() => Some(number.trunc() as i64),
        Any::StringValue(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn float(value: &AnyValue) -> Option<f64> {
    match value.value.as_ref()? {
        Any::DoubleValue(number) => Some(*number),
        Any::IntValue(number) => Some(*number as f64),
        Any::StringValue(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn boolean(value: &AnyValue) -> Option<bool> {
    match value.value.as_ref()? {
        Any::BoolValue(flag) => Some(*flag),
        Any::StringValue(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn json_value(value: &Any) -> Value {
    match value {
        Any::StringValue(text) => json!(text),
        Any::BoolValue(flag) => json!(flag),
        Any::IntValue(number) => json!(number),
        Any::DoubleValue(number) => json!(number),
        Any::BytesValue(bytes) => json!(hex(bytes)),
        Any::ArrayValue(array) => Value::Array(
            array
                .values
                .iter()
                .filter_map(|value| value.value.as_ref().map(json_value))
                .collect(),
        ),
        Any::KvlistValue(list) => Value::Object(
            list.values
                .iter()
                .filter_map(|pair| {
                    Some((
                        pair.key.clone(),
                        json_value(pair.value.as_ref()?.value.as_ref()?),
                    ))
                })
                .collect(),
        ),
        _ => Value::Null,
    }
}

/// `pairs`, and `body` when there is one, as a JSON object's text.
fn json_object(pairs: &[KeyValue], body: Option<&AnyValue>) -> String {
    let mut object: Map<String, Value> = pairs
        .iter()
        .filter_map(|pair| {
            Some((
                pair.key.clone(),
                json_value(pair.value.as_ref()?.value.as_ref()?),
            ))
        })
        .collect();
    if let Some(body) = body.and_then(|body| body.value.as_ref()) {
        object.insert("body".to_owned(), json_value(body));
    }
    Value::Object(object).to_string()
}

/// The `file_path`, or `path`, a tool's JSON input names.
fn file_path(input: &str) -> Option<String> {
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(input) else {
        return None;
    };
    ["file_path", "absolute_path", "path"]
        .iter()
        .find_map(|key| object.get(*key)?.as_str().map(str::to_owned))
}

fn hex(bytes: &[u8]) -> Option<String> {
    (!bytes.is_empty()).then(|| bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn nanos(unix_nano: u64) -> Option<i64> {
    i64::try_from(unix_nano).ok().filter(|&ns| ns > 0)
}

#[cfg(test)]
mod tests {
    use arrow_array::Array;
    use arrow_array::cast::AsArray;

    use super::*;
    use crate::arrow_util::{column, i64_values, strings};

    /// A request in the OTLP JSON encoding, as an exporter with `http/json` sends it.
    fn request(json: &str) -> ExportLogsServiceRequest {
        serde_json::from_str(json).unwrap()
    }

    fn text_of(rows: &RecordBatch, name: &str, i: usize) -> Option<String> {
        let values = strings(column(rows, name).unwrap().as_ref()).unwrap();
        values.is_valid(i).then(|| values.value(i).to_owned())
    }

    #[test]
    fn claude_code_events_map_to_prompts_tools_and_usage() {
        let rows = rows(
            &request(
                r#"{"resourceLogs": [{
                  "resource": {"attributes": [
                    {"key": "service.name", "value": {"stringValue": "claude-code"}},
                    {"key": "service.version", "value": {"stringValue": "2.1.330"}}]},
                  "scopeLogs": [{"logRecords": [
                    {"timeUnixNano": "1796000000000000000", "body": {"stringValue": "claude_code.user_prompt"},
                     "attributes": [
                       {"key": "event.name", "value": {"stringValue": "user_prompt"}},
                       {"key": "session.id", "value": {"stringValue": "e056a855-92e5-481f-8b9a-9ea7a1033f91"}},
                       {"key": "prompt.id", "value": {"stringValue": "p1"}},
                       {"key": "event.sequence", "value": {"intValue": "3"}},
                       {"key": "prompt", "value": {"stringValue": "fix the tests"}}]},
                    {"attributes": [
                       {"key": "event.name", "value": {"stringValue": "tool_result"}},
                       {"key": "session.id", "value": {"stringValue": "e056a855-92e5-481f-8b9a-9ea7a1033f91"}},
                       {"key": "agent_id", "value": {"stringValue": "a3f2c1b4d5e6f7a80"}},
                       {"key": "tool_name", "value": {"stringValue": "Read"}},
                       {"key": "success", "value": {"stringValue": "false"}},
                       {"key": "duration_ms", "value": {"intValue": "12"}},
                       {"key": "tool_input", "value": {"stringValue": "{\"file_path\": \"src/a.rs\"}"}}]},
                    {"attributes": [
                       {"key": "event.name", "value": {"stringValue": "api_request"}},
                       {"key": "session.id", "value": {"stringValue": "e056a855-92e5-481f-8b9a-9ea7a1033f91"}},
                       {"key": "model", "value": {"stringValue": "claude-opus-5-5"}},
                       {"key": "input_tokens", "value": {"intValue": "10"}},
                       {"key": "output_tokens", "value": {"intValue": "20"}},
                       {"key": "cache_read_tokens", "value": {"intValue": "300"}},
                       {"key": "cache_creation_tokens", "value": {"intValue": "40"}},
                       {"key": "cost_usd", "value": {"doubleValue": 0.012}}]}
                  ]}]}]}"#,
            ),
            7,
            42,
        )
        .unwrap();
        assert_eq!(rows.schema(), schema());
        assert_eq!(rows.num_rows(), 3);
        assert_eq!(text_of(&rows, "agent", 0).as_deref(), Some("claude_code"));
        assert_eq!(text_of(&rows, "kind", 0).as_deref(), Some(PROMPT));
        assert_eq!(
            text_of(&rows, "prompt_text", 0).as_deref(),
            Some("fix the tests")
        );
        assert_eq!(
            i64_values(column(&rows, "sequence").unwrap().as_ref()).unwrap()[0],
            Some(3)
        );

        assert_eq!(text_of(&rows, "kind", 1).as_deref(), Some(TOOL_RESULT));
        assert_eq!(
            text_of(&rows, "session_id", 1).as_deref(),
            Some("e056a855-92e5-481f-8b9a-9ea7a1033f91:a3f2c1b4d5e6f7a80")
        );
        assert_eq!(
            text_of(&rows, "parent_session_id", 1).as_deref(),
            Some("e056a855-92e5-481f-8b9a-9ea7a1033f91")
        );
        assert_eq!(text_of(&rows, "file_path", 1).as_deref(), Some("src/a.rs"));
        assert!(column(&rows, "tool_failed").unwrap().as_boolean().value(1));

        assert_eq!(text_of(&rows, "kind", 2).as_deref(), Some(API_REQUEST));
        let input = i64_values(column(&rows, "input_tokens").unwrap().as_ref()).unwrap();
        let cache_write =
            i64_values(column(&rows, "cache_write_tokens").unwrap().as_ref()).unwrap();
        assert_eq!((input[2], cache_write[2]), (Some(10), Some(40)));
        let batches = i64_values(column(&rows, "batch_seq").unwrap().as_ref()).unwrap();
        assert_eq!(batches, vec![Some(7); 3]);
    }

    #[test]
    fn codex_counts_cached_input_apart_and_drops_streamed_progress() {
        let rows = rows(
            &request(
                r#"{"resourceLogs": [{
                  "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "codex_cli_rs"}}]},
                  "scopeLogs": [{"logRecords": [
                    {"attributes": [
                       {"key": "event.name", "value": {"stringValue": "codex.sse_event"}},
                       {"key": "event.kind", "value": {"stringValue": "response.output_text.delta"}},
                       {"key": "conversation.id", "value": {"stringValue": "019a0000-0000-7000-8000-000000000001"}}]},
                    {"attributes": [
                       {"key": "event.name", "value": {"stringValue": "codex.sse_event"}},
                       {"key": "event.kind", "value": {"stringValue": "response.completed"}},
                       {"key": "conversation.id", "value": {"stringValue": "019a0000-0000-7000-8000-000000000001"}},
                       {"key": "input_token_count", "value": {"stringValue": "1000"}},
                       {"key": "cached_token_count", "value": {"intValue": "800"}},
                       {"key": "output_token_count", "value": {"stringValue": "50"}},
                       {"key": "reasoning_token_count", "value": {"intValue": "30"}}]},
                    {"attributes": [
                       {"key": "event.name", "value": {"stringValue": "codex.user_prompt"}},
                       {"key": "conversation.id", "value": {"stringValue": "019a0000-0000-7000-8000-000000000001"}},
                       {"key": "prompt", "value": {"stringValue": "[REDACTED]"}}]}
                  ]}]}]}"#,
            ),
            0,
            42,
        )
        .unwrap();
        assert_eq!(rows.num_rows(), 2);
        assert_eq!(text_of(&rows, "agent", 0).as_deref(), Some("codex"));
        assert_eq!(text_of(&rows, "kind", 0).as_deref(), Some(API_REQUEST));
        let input = i64_values(column(&rows, "input_tokens").unwrap().as_ref()).unwrap();
        let cached = i64_values(column(&rows, "cache_read_tokens").unwrap().as_ref()).unwrap();
        assert_eq!((input[0], cached[0]), (Some(200), Some(800)));
        assert_eq!(text_of(&rows, "kind", 1).as_deref(), Some(PROMPT));
        assert_eq!(text_of(&rows, "prompt_text", 1), None);
    }

    #[test]
    fn gemini_cli_counts_thoughts_as_output() {
        let rows = rows(
            &request(
                r#"{"resourceLogs": [{
                  "resource": {"attributes": [
                    {"key": "service.name", "value": {"stringValue": "gemini-cli"}},
                    {"key": "session.id", "value": {"stringValue": "6f1c2d3e-4a5b-4c6d-8e7f-0a1b2c3d4e5f"}}]},
                  "scopeLogs": [{"logRecords": [
                    {"attributes": [
                       {"key": "event.name", "value": {"stringValue": "gemini_cli.api_response"}},
                       {"key": "model", "value": {"stringValue": "gemini-3-pro"}},
                       {"key": "input_token_count", "value": {"intValue": "500"}},
                       {"key": "cached_content_token_count", "value": {"intValue": "100"}},
                       {"key": "output_token_count", "value": {"intValue": "40"}},
                       {"key": "thoughts_token_count", "value": {"intValue": "60"}}]},
                    {"attributes": [
                       {"key": "event.name", "value": {"stringValue": "gemini_cli.tool_call"}},
                       {"key": "function_name", "value": {"stringValue": "run_shell_command"}},
                       {"key": "function_args", "value": {"stringValue": "{\"command\": \"ls\"}"}},
                       {"key": "success", "value": {"boolValue": true}}]}
                  ]}]}]}"#,
            ),
            0,
            42,
        )
        .unwrap();
        assert_eq!(text_of(&rows, "agent", 0).as_deref(), Some("gemini_cli"));
        assert_eq!(
            text_of(&rows, "session_id", 0).as_deref(),
            Some("6f1c2d3e-4a5b-4c6d-8e7f-0a1b2c3d4e5f")
        );
        let input = i64_values(column(&rows, "input_tokens").unwrap().as_ref()).unwrap();
        let output = i64_values(column(&rows, "output_tokens").unwrap().as_ref()).unwrap();
        assert_eq!((input[0], output[0]), (Some(400), Some(100)));
        assert_eq!(
            text_of(&rows, "tool_name", 1).as_deref(),
            Some("run_shell_command")
        );
        assert!(!column(&rows, "tool_failed").unwrap().as_boolean().value(1));
    }
}
