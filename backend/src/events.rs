//! The `events` table: one row per agent event, in the columns coding agents' telemetry fills.
//!
//! Claude Code and Gemini CLI export OpenTelemetry events keyed by `session.id`, Codex by
//! `conversation.id`; each names prompts, model responses, tool calls and results, and API
//! requests in its own vocabulary, and counts tokens its own way. A row keeps the agent's own
//! event name and every attribute (`event_name`, `attributes`, `resource`) and normalizes what
//! readers filter and add up:
//!
//! - `agent`: a stable ID per agent (`claude_code`, `codex`, `gemini_cli`, ...);
//! - `session_id`: one agent run. A subagent's run is a session of its own, linked to the run that
//!   started it by `parent_session_id` and to the top-level run by `root_session_id`;
//! - `kind`: what happened, one of the kinds below;
//! - tokens: `input_tokens` excludes cached input, which `cache_read_tokens` and
//!   `cache_write_tokens` count; `output_tokens` includes reasoning, which `reasoning_tokens`
//!   also counts. Anthropic reports input that way already; OpenAI and Gemini include cached
//!   input in theirs, so a mapping from them subtracts it.
//!
//! Text the agent redacts by default (prompts, responses, tool input and output) is null when it
//! does. The OTLP receiver fills the table from the agents' own log records (`otlp`); the replay
//! reads SWE-chat's observations as rows (`from_observations`) to make the records its agents
//! export. The columns after `resource` are bookkeeping the receiver leaves 0 or empty: `batch_seq`,
//! which nothing reads but connected Projects' tables require, and the replay's own pass and
//! source session.
//!
//! The last columns are what the receiver reads out of a tool call's input and attributes, so
//! that reads group by narrow text rather than parse `tool_input` or `attributes` (see `otlp`):
//! a shell tool's `command` and the `program` it starts, and an MCP call's `mcp_server` and
//! `mcp_tool`. They come last because a table created before them gains them at its end (see
//! `setup::add_missing_columns`); its earlier rows hold nulls in them. The replay's observation
//! rows leave them null: the receiver fills them from the records the replay exports.

use std::sync::Arc;

use anyhow::Result;
use arrow_array::cast::AsArray;
use arrow_array::types::Decimal128Type;
use arrow_array::{
    Array, ArrayRef, BooleanArray, Float64Array, Int64Array, RecordBatch, StringArray,
    TimestampNanosecondArray,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use serde_json::{Map, Value};

use crate::arrow_util::{column, i64_values, strings};
use crate::engine::{count_of, json_object, text};

/// A user's prompt.
pub const PROMPT: &str = "prompt";
/// A prompt the user queued while the agent worked.
pub const QUEUED_PROMPT: &str = "queued_prompt";
/// The model's answer.
pub const RESPONSE: &str = "response";
/// The model's reasoning.
pub const THINKING: &str = "thinking";
/// A tool call, with its input.
pub const TOOL_CALL: &str = "tool_call";
/// A tool call's result, with its output.
pub const TOOL_RESULT: &str = "tool_result";
/// A summary that replaced a compacted stretch of the conversation.
pub const COMPACTION: &str = "compaction";
/// A request to the model, with its usage.
pub const API_REQUEST: &str = "api_request";
/// A request to the model that failed.
pub const API_ERROR: &str = "api_error";
/// The session as a whole, which carries its outcome once it ended.
pub const SESSION: &str = "session";
/// Claude Code's span over one prompt's turn, which arrives once the turn ended (see `traces`).
pub const INTERACTION: &str = "interaction";
/// Harness bookkeeping: attachments, progress, streamed output.
pub const OTHER: &str = "other";

/// The columns of `events`, in order.
pub fn schema() -> SchemaRef {
    let time = DataType::Timestamp(TimeUnit::Nanosecond, None);
    let text = |name: &str| Field::new(name, DataType::Utf8, true);
    let int = |name: &str| Field::new(name, DataType::Int64, true);
    Arc::new(Schema::new(vec![
        Field::new("observed_time", time.clone(), true),
        Field::new("event_time", time, true),
        int("duration_ms"),
        text("agent"),
        text("agent_version"),
        text("agent_type"),
        text("session_id"),
        text("parent_session_id"),
        text("root_session_id"),
        text("prompt_id"),
        int("sequence"),
        text("event_id"),
        text("trace_id"),
        text("span_id"),
        text("parent_span_id"),
        text("kind"),
        text("event_name"),
        text("tool_name"),
        text("tool_call_id"),
        text("tool_decision"),
        Field::new("tool_failed", DataType::Boolean, true),
        text("tool_input"),
        text("tool_output"),
        text("model"),
        int("input_tokens"),
        int("output_tokens"),
        int("cache_read_tokens"),
        int("cache_write_tokens"),
        int("reasoning_tokens"),
        Field::new("cost_usd", DataType::Float64, true),
        text("prompt_text"),
        text("response_text"),
        text("user_id"),
        text("organization_id"),
        text("repo"),
        text("terminal"),
        text("ai_title"),
        text("bash_category"),
        text("prompt_intent"),
        text("prompt_pushback"),
        text("file_path"),
        text("attributes"),
        text("resource"),
        Field::new("batch_seq", DataType::Int64, false),
        Field::new("replay_pass", DataType::Int64, false),
        text("source_session_id"),
        text("command"),
        text("program"),
        text("mcp_server"),
        text("mcp_tool"),
    ]))
}

/// SWE-chat's observations as `events` rows, in batch 0.
/// `subagent_titles` holds the title of each row a subagent's session starts with.
///
/// SWE-chat records each agent's transcript in one shape: `type` TOOL for a tool call, an EVENT
/// named for the tool with `event_name` tool_result for its result, EVENTs named for prompts,
/// responses and reasoning, and a SPAN named `session` with the outcome. Payloads are JSON text
/// `{"content": ...}`, and annotations such as the repo and the prompt's intent sit in
/// `attributes`. It records no per-request usage, cache tokens or cost.
pub fn from_observations(
    rows: &RecordBatch,
    subagent_titles: &[Option<String>],
) -> Result<RecordBatch> {
    let count = rows.num_rows();
    let text_of = |name: &str| strings(column(rows, name)?.as_ref());
    let (types, names, event_names) = (text_of("type")?, text_of("name")?, text_of("event_name")?);
    let (inputs, outputs) = (text_of("input")?, text_of("output")?);
    let sessions = text_of("session_id")?;
    let parents = text_of("parent_session_id")?;
    let services = text_of("service_name")?;
    let attributes_text = text_of("attributes")?;
    let attributes: Vec<Map<String, Value>> = attributes_text.iter().map(json_object).collect();

    let kinds: Vec<&'static str> = (0..count)
        .map(|i| {
            kind_of(
                value(&types, i),
                value(&names, i),
                value(&event_names, i),
                value(&outputs, i),
            )
        })
        .collect();
    let of_kind = |kind: &str, i: usize| kinds[i] == kind;

    let tokens = |name: &str| -> Result<Int64Array> {
        Ok(i64_values(column(rows, name)?.as_ref())?
            .into_iter()
            .zip(&attributes)
            .map(|(typed, attributes)| typed.or_else(|| count_of(attributes.get(name))))
            .collect())
    };
    let attribute = |key: &str| -> StringArray {
        attributes
            .iter()
            .map(|attributes| member_text(attributes.get(key)))
            .collect()
    };
    let texts =
        |pick: &dyn Fn(usize) -> Option<String>| -> StringArray { (0..count).map(pick).collect() };

    let tool_inputs = texts(&|i| {
        of_kind(TOOL_CALL, i)
            .then(|| payload_text(value(&inputs, i)))
            .flatten()
    });
    let tool_outputs = texts(&|i| {
        of_kind(TOOL_RESULT, i)
            .then(|| payload_text(value(&outputs, i)).or_else(|| payload_text(value(&inputs, i))))
            .flatten()
    });
    let tool_failed: BooleanArray = (0..count)
        .map(|i| {
            of_kind(TOOL_RESULT, i)
                .then(|| tool_outputs.is_valid(i) && reports_failure(tool_outputs.value(i)))
        })
        .collect();
    let prompts = texts(&|i| match kinds[i] {
        PROMPT => payload_text(value(&inputs, i)),
        QUEUED_PROMPT => queued_prompt(value(&outputs, i)),
        _ => None,
    });
    let responses = texts(&|i| match kinds[i] {
        RESPONSE | THINKING => {
            payload_text(value(&outputs, i)).or_else(|| payload_text(value(&inputs, i)))
        }
        COMPACTION => compaction_summary(value(&outputs, i)),
        _ => None,
    });
    let titles = texts(&|i| {
        (value(&names, i) == Some("ai_title"))
            .then(|| {
                let title = payload_text(value(&outputs, i));
                text(json_object(title.as_deref()).get("aiTitle"))
            })
            .flatten()
            .or_else(|| subagent_titles[i].clone())
    });
    let tool_names = texts(&|i| {
        (of_kind(TOOL_CALL, i) || of_kind(TOOL_RESULT, i))
            .then(|| value(&names, i).map(str::to_owned))
            .flatten()
    });
    let file_paths = texts(&|i| {
        of_kind(TOOL_CALL, i)
            .then(|| file_path(value(&inputs, i)))
            .flatten()
    });
    let roots = texts(&|i| {
        // A subagent's session is `<parent>:<call>`, so its root is the part before the first `:`.
        let session = value(&sessions, i)?;
        Some(match value(&parents, i) {
            Some(parent) => parent.split(':').next().unwrap_or(parent).to_owned(),
            None => session.to_owned(),
        })
    });
    let event_name_values = texts(&|i| {
        value(&event_names, i)
            .or(value(&names, i))
            .map(str::to_owned)
    });
    let agents = texts(&|i| value(&services, i).and_then(agent_id));
    let durations: Int64Array = i64_values(column(rows, "duration_ns")?.as_ref())?
        .into_iter()
        .map(|ns| ns.map(|ns| ns / 1_000_000))
        .collect();
    let costs: Float64Array = match column(rows, "provided_total_cost_usd")?.data_type() {
        DataType::Decimal128(_, scale) => {
            let scale = 10f64.powi(i32::from(*scale));
            column(rows, "provided_total_cost_usd")?
                .as_primitive::<Decimal128Type>()
                .iter()
                .map(|cost| cost.map(|cost| cost as f64 / scale))
                .collect()
        }
        _ => Float64Array::new_null(count),
    };
    let kind_values: StringArray = kinds.iter().map(|kind| Some(*kind)).collect();
    let nulls = || -> ArrayRef { Arc::new(StringArray::new_null(count)) };
    let int_nulls = || -> ArrayRef { Arc::new(Int64Array::new_null(count)) };
    let same = |name: &str| -> Result<ArrayRef> { Ok(Arc::clone(column(rows, name)?)) };
    let time = |name: &str| -> Result<ArrayRef> {
        let values: TimestampNanosecondArray = i64_values(column(rows, name)?.as_ref())?
            .into_iter()
            .collect();
        Ok(Arc::new(values))
    };
    let as_text = |name: &str| -> Result<ArrayRef> { Ok(Arc::new(text_of(name)?)) };

    let columns: Vec<ArrayRef> = vec![
        time("observed_time")?,
        time("start_time")?,
        Arc::new(durations),
        Arc::new(agents),
        as_text("service_version")?,
        as_text("scope_name")?,
        Arc::new(sessions.clone()),
        Arc::new(parents.clone()),
        Arc::new(roots),
        nulls(),
        Arc::new(Int64Array::from(i64_values(
            column(rows, "session_seq")?.as_ref(),
        )?)),
        as_text("id")?,
        as_text("trace_id")?,
        as_text("span_id")?,
        as_text("parent_span_id")?,
        Arc::new(kind_values),
        Arc::new(event_name_values),
        Arc::new(tool_names),
        as_text("correlation_id")?,
        nulls(),
        Arc::new(tool_failed),
        Arc::new(tool_inputs),
        Arc::new(tool_outputs),
        as_text("provided_model_name")?,
        Arc::new(tokens("input_tokens")?),
        Arc::new(tokens("output_tokens")?),
        int_nulls(),
        int_nulls(),
        int_nulls(),
        Arc::new(costs),
        Arc::new(prompts),
        Arc::new(responses),
        as_text("user_id")?,
        nulls(),
        Arc::new(attribute("repo_id")),
        nulls(),
        Arc::new(titles),
        Arc::new(attribute("bash_category")),
        Arc::new(attribute("prompt_intent")),
        Arc::new(attribute("prompt_pushback")),
        Arc::new(file_paths),
        Arc::new(attributes_text),
        as_text("resource")?,
        Arc::new(Int64Array::from(vec![0; count])),
        same("replay_pass")?,
        as_text("source_session_id")?,
        nulls(),
        nulls(),
        nulls(),
        nulls(),
    ];
    Ok(RecordBatch::try_new(schema(), columns)?)
}

/// Row `i` of `array`, or none when it is null.
fn value(array: &StringArray, i: usize) -> Option<&str> {
    array.is_valid(i).then(|| array.value(i))
}

/// What a SWE-chat observation records, as one of the kinds above.
fn kind_of(
    observation: Option<&str>,
    name: Option<&str>,
    event_name: Option<&str>,
    output: Option<&str>,
) -> &'static str {
    if observation == Some("TOOL") {
        return TOOL_CALL;
    }
    if observation == Some("SPAN") && name == Some("session") {
        return SESSION;
    }
    if event_name == Some("tool_result") {
        return TOOL_RESULT;
    }
    match name {
        Some("user_prompt") => PROMPT,
        Some("assistant_response") => RESPONSE,
        Some("assistant_thinking" | "other:codex_reasoning_block") => THINKING,
        Some("summary") => COMPACTION,
        Some("queue_operation") if queued_prompt(output).is_some() => QUEUED_PROMPT,
        _ => OTHER,
    }
}

/// The text of a SWE-chat payload: the `content` string of its JSON, the JSON text of a
/// `content` that is not a string, or the payload itself when it is not that shape.
fn payload_text(payload: Option<&str>) -> Option<String> {
    let payload = payload.filter(|payload| !payload.is_empty())?;
    match serde_json::from_str::<Value>(payload) {
        Ok(Value::Object(mut object)) => match object.remove("content")? {
            Value::Null => None,
            Value::String(content) => Some(content),
            content => Some(content.to_string()),
        },
        _ => Some(payload.to_owned()),
    }
}

/// The prompt a `queue_operation` enqueued, from its `{"operation", "content"}` payload.
fn queued_prompt(output: Option<&str>) -> Option<String> {
    let entry = json_object(payload_text(output).as_deref());
    (entry.get("operation").and_then(Value::as_str) == Some("enqueue"))
        .then(|| text(entry.get("content")))
        .flatten()
}

/// The summary a compaction left, from its `{"summary"}` payload.
fn compaction_summary(output: Option<&str>) -> Option<String> {
    text(json_object(payload_text(output).as_deref()).get("summary"))
}

/// A JSON value as `spql.json.get` coerces it to text: a string as it is, other scalars and
/// containers as JSON text, null as none.
fn member_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

/// Whether a tool result's text reports a failure: a tool error, or a command's nonzero exit code.
fn reports_failure(output: &str) -> bool {
    output.starts_with("<tool_use_error>")
        || output
            .strip_prefix("Exit code ")
            .and_then(|rest| rest.chars().next())
            .is_some_and(|digit| ('1'..='9').contains(&digit))
}

/// The `file_path` a tool call's input names, from its `content` object or the JSON text of one.
fn file_path(input: Option<&str>) -> Option<String> {
    let object = match json_object(input).remove("content")? {
        Value::Object(object) => object,
        Value::String(text) => json_object(Some(&text)),
        _ => return None,
    };
    member_text(object.get("file_path"))
}

/// The stable ID of the agent a `service.name` names: SWE-chat's display names and the agents'
/// own OpenTelemetry service names map to one ID each; others become snake case.
pub fn agent_id(service: &str) -> Option<String> {
    let known = match service {
        "Claude Code" | "claude-code" | "claude-code-desktop" => "claude_code",
        "Codex" | "Codex CLI" | "codex_cli_rs" | "codex_exec" | "codex_vscode" => "codex",
        "Gemini CLI" | "gemini-cli" => "gemini_cli",
        "OpenCode" | "opencode" => "opencode",
        "Copilot CLI" | "github-copilot" | "copilot-chat" => "copilot",
        "Pi" | "Pi Coding Agent" => "pi",
        "unknown" | "" => return None,
        other => {
            let id: String = other
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            return Some(id.trim_matches('_').to_owned()).filter(|id| !id.is_empty());
        }
    };
    Some(known.to_owned())
}

#[cfg(test)]
mod tests {
    use arrow_array::Decimal128Array;
    use serde_json::json;

    use super::*;

    /// Three SWE-chat observations of one session, in the columns the replay hands over: a
    /// prompt, a Bash call and its failed result.
    fn observations() -> RecordBatch {
        let text = |values: [Option<&str>; 3]| -> ArrayRef {
            Arc::new(StringArray::from(values.to_vec()))
        };
        let same = |value: &str| text([Some(value); 3]);
        let none = || text([None; 3]);
        let times = || -> ArrayRef { Arc::new(TimestampNanosecondArray::from(vec![1, 2, 3])) };
        RecordBatch::try_from_iter([
            ("type", text([Some("EVENT"), Some("TOOL"), Some("EVENT")])),
            (
                "name",
                text([Some("user_prompt"), Some("Bash"), Some("Bash")]),
            ),
            (
                "event_name",
                text([Some("user_prompt"), Some("tool_use"), Some("tool_result")]),
            ),
            (
                "input",
                text([
                    Some(r#"{"content": "fix it"}"#),
                    Some(r#"{"content": {"command": "ls"}}"#),
                    None,
                ]),
            ),
            (
                "output",
                text([None, None, Some(r#"{"content": "Exit code 1"}"#)]),
            ),
            ("session_id", same("s~p1g0k0")),
            ("parent_session_id", none()),
            ("service_name", same("Claude Code")),
            ("service_version", same("2.1.0")),
            ("scope_name", none()),
            ("attributes", same(r#"{"repo_id": "r", "input_tokens": 7}"#)),
            (
                "input_tokens",
                Arc::new(Int64Array::from(vec![None, None, Some(3)])),
            ),
            ("output_tokens", Arc::new(Int64Array::new_null(3))),
            (
                "duration_ns",
                Arc::new(Int64Array::from(vec![None, None, Some(2_000_000)])),
            ),
            (
                "provided_total_cost_usd",
                Arc::new(
                    Decimal128Array::from(vec![None, None, None])
                        .with_precision_and_scale(18, 12)
                        .unwrap(),
                ),
            ),
            ("observed_time", times()),
            ("start_time", times()),
            ("session_seq", Arc::new(Int64Array::from(vec![1, 2, 3]))),
            ("id", text([Some("a"), Some("b"), Some("c")])),
            ("trace_id", same("t")),
            ("span_id", none()),
            ("parent_span_id", none()),
            ("correlation_id", text([None, Some("call1"), Some("call1")])),
            ("provided_model_name", none()),
            ("user_id", same("u")),
            ("resource", none()),
            ("replay_pass", Arc::new(Int64Array::from(vec![0, 0, 0]))),
            ("source_session_id", same("s")),
        ])
        .unwrap()
    }

    #[test]
    fn a_batch_of_observations_becomes_rows_of_the_events_schema() {
        let rows = from_observations(&observations(), &[None, None, None]).unwrap();
        assert_eq!(rows.schema(), schema());
        let text = |name: &str, i: usize| {
            let values = strings(column(&rows, name).unwrap().as_ref()).unwrap();
            values.is_valid(i).then(|| values.value(i).to_owned())
        };
        assert_eq!(text("kind", 0).as_deref(), Some(PROMPT));
        assert_eq!(text("prompt_text", 0).as_deref(), Some("fix it"));
        assert_eq!(text("kind", 1).as_deref(), Some(TOOL_CALL));
        assert_eq!(
            text("tool_input", 1).as_deref(),
            Some(r#"{"command":"ls"}"#)
        );
        assert_eq!(text("tool_call_id", 2).as_deref(), Some("call1"));
        assert_eq!(text("tool_output", 2).as_deref(), Some("Exit code 1"));
        assert!(column(&rows, "tool_failed").unwrap().as_boolean().value(2));
        assert_eq!(text("agent", 0).as_deref(), Some("claude_code"));
        assert_eq!(text("root_session_id", 0).as_deref(), Some("s~p1g0k0"));
        assert_eq!(text("repo", 0).as_deref(), Some("r"));
        let input_tokens = i64_values(column(&rows, "input_tokens").unwrap().as_ref()).unwrap();
        assert_eq!(input_tokens, vec![Some(7), Some(7), Some(3)]);
        let durations = i64_values(column(&rows, "duration_ms").unwrap().as_ref()).unwrap();
        assert_eq!(durations[2], Some(2));
    }

    #[test]
    fn observations_map_to_kinds_text_and_failures_as_the_app_reads_them() {
        assert_eq!(
            kind_of(Some("TOOL"), Some("Bash"), Some("tool_use"), None),
            TOOL_CALL
        );
        assert_eq!(
            kind_of(Some("EVENT"), Some("Bash"), Some("tool_result"), None),
            TOOL_RESULT
        );
        assert_eq!(kind_of(Some("SPAN"), Some("session"), None, None), SESSION);
        assert_eq!(
            kind_of(
                Some("EVENT"),
                Some("other:codex_reasoning_block"),
                None,
                None
            ),
            THINKING
        );
        let queued =
            r#"{"content": "{\"operation\": \"enqueue\", \"content\": \"also fix the docs\"}"}"#;
        assert_eq!(
            kind_of(Some("EVENT"), Some("queue_operation"), None, Some(queued)),
            QUEUED_PROMPT
        );
        assert_eq!(
            queued_prompt(Some(queued)).as_deref(),
            Some("also fix the docs")
        );
        assert_eq!(
            kind_of(Some("EVENT"), Some("queue_operation"), None, Some("{}")),
            OTHER
        );

        assert_eq!(
            payload_text(Some(r#"{"content": "hi"}"#)).as_deref(),
            Some("hi")
        );
        assert_eq!(
            payload_text(Some(r#"{"content": {"a": 1}}"#)).as_deref(),
            Some(r#"{"a":1}"#)
        );
        assert_eq!(payload_text(Some("plain")).as_deref(), Some("plain"));

        assert!(reports_failure(
            "<tool_use_error>File has not been read yet</tool_use_error>"
        ));
        assert!(reports_failure("Exit code 2\nerror: no such file"));
        assert!(!reports_failure("Exit code 0"));
        assert!(!reports_failure("ok\nExit code 1"));

        let object = r#"{"content": {"file_path": "src/a.rs", "old_string": "x"}}"#;
        let text = r#"{"content": "{\"file_path\": \"src/b.rs\"}"}"#;
        assert_eq!(file_path(Some(object)).as_deref(), Some("src/a.rs"));
        assert_eq!(file_path(Some(text)).as_deref(), Some("src/b.rs"));
        assert_eq!(member_text(Some(&json!(true))).as_deref(), Some("true"));

        assert_eq!(agent_id("Claude Code").as_deref(), Some("claude_code"));
        assert_eq!(agent_id("codex_cli_rs").as_deref(), Some("codex"));
        assert_eq!(
            agent_id("Factory AI Droid").as_deref(),
            Some("factory_ai_droid")
        );
        assert_eq!(agent_id("unknown"), None);
    }
}
