//! Subagents as child sessions.
//!
//! Claude Code runs a subagent for each `Task` tool call and logs the subagent's messages into the
//! parent's transcript as `progress` entries of type `agent_progress`. SWE-chat keeps them as
//! `progress` rows of the parent session, with the whole entry as JSON in `output`. The replay
//! writes each of those rows as a row of the subagent's own session instead, so every reader sees
//! a subagent as a session with a parent:
//!
//! - The subagent's session ID is its parent's, a colon, and the replayed ID of the `Task` call
//!   that started it: `<parent>:<call>`. `parent_session_id` names the parent.
//! - The subagent's prompt becomes a `user_prompt` row, its tool calls `TOOL` rows named after the
//!   tool, and their results `tool_result` events. `correlation_id` pairs a call with its result,
//!   as in the parent; on the prompt row it is the `Task` call.
//! - `scope_name` holds the subagent's type as the `Task` call names it (`Explore`, `Plan`, ...),
//!   and the prompt row carries the call's description as the session's title.
//!
//! Each source row still gives one live row, so the replay's schedule and resume are unchanged.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use arrow_array::{Array, ArrayRef, Int64Array, RecordBatch, StringArray};
use serde_json::{Value, json};
use spiral::{Expression, ScanOptions, Table, expr};

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::engine::{content, json_object, text};

/// What a `Task` call says about the subagent it starts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spawn {
    pub agent_type: Option<String>,
    pub description: Option<String>,
}

/// The source's `Task` calls, by source session and call ID.
#[derive(Debug, Default)]
pub struct Spawns(HashMap<(String, String), Spawn>);

impl Spawns {
    /// Reads every `Task` call of the source; there are a few hundred.
    pub async fn read(source: &Table) -> Result<Self> {
        let filter = expr::and(
            expr::eq(expr::col("type"), expr::lit("TOOL")),
            expr::eq(expr::col("name"), expr::lit("Task")),
        );
        let scan = source
            .scan(ScanOptions {
                columns: Some(
                    ["session_id", "correlation_id", "input"]
                        .map(str::to_owned)
                        .to_vec(),
                ),
                filter: Some(Expression::try_from(filter).map_err(|error| anyhow!("{error}"))?),
                // It reads the whole source; the default gibibyte ahead would outgrow the replayer.
                read_ahead_bytes: Some(64 << 20),
                ..ScanOptions::default()
            })
            .await?;
        let rows = read_all(scan).await?;
        let sessions = strings(column(&rows, "session_id")?.as_ref())?;
        let calls = strings(column(&rows, "correlation_id")?.as_ref())?;
        let inputs = strings(column(&rows, "input")?.as_ref())?;
        let mut spawns = HashMap::new();
        for i in 0..rows.num_rows() {
            if !sessions.is_valid(i) || !calls.is_valid(i) {
                continue;
            }
            let input =
                json_object(content(inputs.is_valid(i).then(|| inputs.value(i))).as_deref());
            spawns.insert(
                (sessions.value(i).to_owned(), calls.value(i).to_owned()),
                Spawn {
                    agent_type: text(input.get("subagent_type")),
                    description: text(input.get("description")),
                },
            );
        }
        Ok(Self(spawns))
    }

    fn get(&self, session: &str, call: &str) -> Option<&Spawn> {
        self.0.get(&(session.to_owned(), call.to_owned()))
    }

    #[cfg(test)]
    pub fn from_entries(
        entries: impl IntoIterator<Item = ((&'static str, &'static str), Spawn)>,
    ) -> Self {
        Self(
            entries
                .into_iter()
                .map(|((session, call), spawn)| ((session.to_owned(), call.to_owned()), spawn))
                .collect(),
        )
    }
}

/// One subagent message, from an `agent_progress` row.
#[derive(Debug, PartialEq)]
struct Message {
    agent_id: Option<String>,
    /// The parent's `Task` call that started the subagent.
    call: String,
    step: Step,
}

#[derive(Debug, PartialEq)]
enum Step {
    Prompt {
        text: String,
    },
    ToolCall {
        id: Option<String>,
        tool: String,
        input: Value,
        model: Option<String>,
        input_tokens: i64,
        output_tokens: i64,
    },
    ToolResult {
        id: Option<String>,
        output: String,
    },
}

/// The subagent message a `progress` row's output holds, if it holds one.
fn message(output: &str) -> Option<Message> {
    let entry = json_object(content(Some(output)).as_deref());
    let data = entry.get("data")?.as_object()?;
    if data.get("type")?.as_str()? != "agent_progress" {
        return None;
    }
    let call = text(entry.get("parentToolUseID"))?;
    let envelope = data.get("message")?.as_object()?;
    let body = envelope.get("message")?.as_object()?;
    let block = body.get("content")?.as_array()?.first()?.as_object()?;
    let step = match (
        text(envelope.get("type"))?.as_str(),
        text(block.get("type"))?.as_str(),
    ) {
        ("user", "text") => Step::Prompt {
            text: text(block.get("text"))?,
        },
        ("assistant", "tool_use") => {
            let usage = body.get("usage").and_then(Value::as_object);
            let tokens = |name: &str| {
                usage
                    .and_then(|usage| usage.get(name))
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
            };
            Step::ToolCall {
                id: text(block.get("id")),
                tool: text(block.get("name"))?,
                input: block.get("input").cloned().unwrap_or(Value::Null),
                model: text(body.get("model")),
                input_tokens: tokens("input_tokens"),
                output_tokens: tokens("output_tokens"),
            }
        }
        ("user", "tool_result") => Step::ToolResult {
            id: text(block.get("tool_use_id")),
            output: result_text(block.get("content")),
        },
        _ => return None,
    };
    Some(Message {
        agent_id: text(data.get("agentId")),
        call,
        step,
    })
}

/// A tool result's content: its text, or the text blocks of a block list, one per line.
fn result_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| text(block.get("text")))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A batch with its subagent rows moved to the subagents' sessions, and the title each row gives
/// its session: a subagent's description, on its prompt row.
pub struct Children {
    pub rows: RecordBatch,
    pub titles: Vec<Option<String>>,
}

/// The new values of a row that moves to a subagent's session.
struct Child {
    session_id: String,
    parent_session_id: String,
    agent_type: Option<String>,
    step: StepRow,
    attributes: String,
}

/// The values a subagent message gives its row.
struct StepRow {
    kind: &'static str,
    name: String,
    turn_type: &'static str,
    role: &'static str,
    correlation_id: Option<String>,
    input: Option<String>,
    output: Option<String>,
    model: Option<String>,
    input_tokens: i64,
    output_tokens: i64,
}

impl StepRow {
    /// `step` as a row; `replayed` gives an ID of the source its replayed form.
    fn of(step: Step, call: &str, replayed: impl Fn(&str) -> String) -> Self {
        match step {
            Step::Prompt { text } => Self {
                kind: "EVENT",
                name: "user_prompt".to_owned(),
                turn_type: "user_prompt",
                role: "user",
                correlation_id: Some(replayed(call)),
                input: Some(json!({ "content": text }).to_string()),
                output: None,
                model: None,
                input_tokens: 0,
                output_tokens: 0,
            },
            Step::ToolCall {
                id,
                tool,
                input,
                model,
                input_tokens,
                output_tokens,
            } => Self {
                kind: "TOOL",
                name: tool,
                turn_type: "tool_use",
                role: "tool_use",
                correlation_id: id.as_deref().map(&replayed),
                input: Some(json!({ "content": input.to_string() }).to_string()),
                output: None,
                model,
                input_tokens,
                output_tokens,
            },
            Step::ToolResult { id, output } => Self {
                kind: "EVENT",
                name: "tool_result".to_owned(),
                turn_type: "tool_result",
                role: "tool_result",
                correlation_id: id.as_deref().map(&replayed),
                input: None,
                output: Some(json!({ "content": output }).to_string()),
                model: None,
                input_tokens: 0,
                output_tokens: 0,
            },
        }
    }
}

/// `rows`, replayed rows of one batch, with each `agent_progress` row rewritten as a row of the
/// subagent's session.
pub fn as_child_sessions(rows: &RecordBatch, spawns: &Spawns) -> Result<Children> {
    let count = rows.num_rows();
    let names = strings(column(rows, "name")?.as_ref())?;
    let outputs = strings(column(rows, "output")?.as_ref())?;
    let sessions = strings(column(rows, "session_id")?.as_ref())?;
    let sources = strings(column(rows, "source_session_id")?.as_ref())?;
    let attributes = strings(column(rows, "attributes")?.as_ref())?;

    let mut titles = vec![None; count];
    let mut children: Vec<Option<Child>> = Vec::with_capacity(count);
    for (i, title) in titles.iter_mut().enumerate() {
        let is_progress = names.is_valid(i) && names.value(i) == "progress";
        let output = (is_progress && outputs.is_valid(i)).then(|| outputs.value(i));
        // Most progress rows stream a command's output; only parse the subagents'.
        let message = output
            .filter(|output| output.contains("agent_progress"))
            .and_then(message);
        let (Some(message), true) = (message, sessions.is_valid(i)) else {
            children.push(None);
            continue;
        };
        let parent = sessions.value(i);
        // What the replay appended to the source's IDs for the session this row is played in.
        let suffix = sources
            .is_valid(i)
            .then(|| parent.strip_prefix(sources.value(i)))
            .flatten()
            .unwrap_or_default();
        let replayed = |id: &str| format!("{id}{suffix}");
        let spawn = sources
            .is_valid(i)
            .then(|| spawns.get(sources.value(i), &message.call))
            .flatten();
        if matches!(message.step, Step::Prompt { .. }) {
            *title = spawn.and_then(|spawn| spawn.description.clone());
        }
        let agent_type = spawn.and_then(|spawn| spawn.agent_type.clone());
        let step = StepRow::of(message.step, &message.call, replayed);

        let mut patch = json_object(attributes.is_valid(i).then(|| attributes.value(i)));
        for (key, value) in [
            ("turn_type", json!(step.turn_type)),
            ("role", json!(step.role)),
            (
                "tool_name",
                json!((step.kind == "TOOL").then_some(&step.name)),
            ),
            ("input_tokens", json!(step.input_tokens)),
            ("output_tokens", json!(step.output_tokens)),
            ("agent_id", json!(message.agent_id)),
            ("subagent_type", json!(agent_type)),
        ] {
            patch.insert(key.to_owned(), value);
        }
        children.push(Some(Child {
            session_id: format!("{parent}:{}", replayed(&message.call)),
            parent_session_id: parent.to_owned(),
            agent_type,
            step,
            attributes: Value::Object(patch).to_string(),
        }));
    }
    if children.iter().all(Option::is_none) {
        return Ok(Children {
            rows: rows.clone(),
            titles,
        });
    }

    let strings_of = |pick: fn(&Child) -> Option<&str>| -> Vec<Option<Option<String>>> {
        children
            .iter()
            .map(|child| child.as_ref().map(|child| pick(child).map(str::to_owned)))
            .collect()
    };
    let replacements: Vec<(&str, Vec<Option<Option<String>>>)> = vec![
        ("session_id", strings_of(|c| Some(&c.session_id))),
        (
            "parent_session_id",
            strings_of(|c| Some(&c.parent_session_id)),
        ),
        ("type", strings_of(|c| Some(c.step.kind))),
        ("name", strings_of(|c| Some(&c.step.name))),
        ("event_name", strings_of(|c| Some(c.step.turn_type))),
        (
            "correlation_id",
            strings_of(|c| c.step.correlation_id.as_deref()),
        ),
        ("input", strings_of(|c| c.step.input.as_deref())),
        ("output", strings_of(|c| c.step.output.as_deref())),
        (
            "provided_model_name",
            strings_of(|c| c.step.model.as_deref()),
        ),
        ("scope_name", strings_of(|c| c.agent_type.as_deref())),
        ("attributes", strings_of(|c| Some(&c.attributes))),
    ];
    let mut replaced: HashMap<&str, ArrayRef> = HashMap::new();
    for (name, values) in replacements {
        let original = column(rows, name)?;
        let before = strings(original.as_ref())?;
        let after: StringArray = values
            .into_iter()
            .enumerate()
            .map(|(i, value)| match value {
                Some(value) => value,
                None => before.is_valid(i).then(|| before.value(i).to_owned()),
            })
            .collect();
        replaced.insert(name, arrow_cast::cast(&after, original.data_type())?);
    }
    for (name, pick) in [
        (
            "input_tokens",
            (|c: &Child| c.step.input_tokens) as fn(&Child) -> i64,
        ),
        ("output_tokens", |c: &Child| c.step.output_tokens),
    ] {
        let original = column(rows, name)?;
        let before = i64_values(original.as_ref())?;
        let after: Int64Array = children
            .iter()
            .zip(before)
            .map(|(child, before)| child.as_ref().map_or(before, |c| Some(pick(c))))
            .collect();
        replaced.insert(name, arrow_cast::cast(&after, original.data_type())?);
    }
    let schema = rows.schema();
    let columns = schema
        .fields()
        .iter()
        .zip(rows.columns())
        .map(|(field, values)| {
            replaced
                .remove(field.name().as_str())
                .unwrap_or_else(|| Arc::clone(values))
        })
        .collect();
    Ok(Children {
        rows: RecordBatch::try_new(schema, columns)?,
        titles,
    })
}

#[cfg(test)]
mod tests {
    use arrow_schema::{DataType, Field, Schema};

    use super::*;

    /// A `progress` row's output: SWE-chat's JSON text around Claude Code's entry.
    fn progress(message: Value) -> String {
        let entry = json!({
            "type": "progress",
            "parentToolUseID": "toolu_task",
            "data": { "type": "agent_progress", "agentId": "a1", "message": message },
        });
        json!({ "content": entry.to_string() }).to_string()
    }

    fn batch(rows: &[(&str, Option<String>)]) -> RecordBatch {
        let schema = Arc::new(Schema::new(
            [
                "session_id",
                "parent_session_id",
                "source_session_id",
                "type",
                "name",
                "event_name",
                "correlation_id",
                "input",
                "output",
                "provided_model_name",
                "scope_name",
                "attributes",
            ]
            .map(|name| Field::new(name, DataType::Utf8, true))
            .into_iter()
            .chain([
                Field::new("input_tokens", DataType::Int64, true),
                Field::new("output_tokens", DataType::Int64, true),
                Field::new("replay_pass", DataType::Int64, false),
            ])
            .collect::<Vec<_>>(),
        ));
        let n = rows.len();
        let same =
            |value: Option<&str>| -> ArrayRef { Arc::new(StringArray::from(vec![value; n])) };
        RecordBatch::try_new(
            schema,
            vec![
                same(Some("s~r2")),
                same(None),
                same(Some("s")),
                same(Some("EVENT")),
                Arc::new(StringArray::from(
                    rows.iter().map(|(name, _)| Some(*name)).collect::<Vec<_>>(),
                )),
                same(Some("progress")),
                same(None),
                same(None),
                Arc::new(StringArray::from(
                    rows.iter()
                        .map(|(_, output)| output.clone())
                        .collect::<Vec<_>>(),
                )),
                same(None),
                same(None),
                same(Some(r#"{"turn_type":"progress","repo_id":"o/r"}"#)),
                Arc::new(Int64Array::from(vec![None; n])),
                Arc::new(Int64Array::from(vec![None; n])),
                Arc::new(Int64Array::from(vec![2; n])),
            ],
        )
        .unwrap()
    }

    fn values(rows: &RecordBatch, name: &str) -> Vec<Option<String>> {
        strings(column(rows, name).unwrap().as_ref())
            .unwrap()
            .iter()
            .map(|value| value.map(str::to_owned))
            .collect()
    }

    #[test]
    fn moves_subagent_messages_to_the_subagents_session() {
        let spawns = Spawns::from_entries([(
            ("s", "toolu_task"),
            Spawn {
                agent_type: Some("Explore".to_owned()),
                description: Some("Find the parser".to_owned()),
            },
        )]);
        let rows = batch(&[
            (
                "progress",
                Some(progress(
                    json!({ "type": "user", "message": { "role": "user",
                    "content": [{ "type": "text", "text": "Find where we parse SQL" }] } }),
                )),
            ),
            (
                "progress",
                Some(progress(
                    json!({ "type": "assistant", "message": { "model": "claude-haiku-4-5",
                    "usage": { "input_tokens": 12, "output_tokens": 3 },
                    "content": [{ "type": "tool_use", "id": "toolu_grep", "name": "Grep", "input": { "pattern": "parse" } }] } }),
                )),
            ),
            (
                "progress",
                Some(progress(
                    json!({ "type": "user", "message": { "role": "user",
                    "content": [{ "type": "tool_result", "tool_use_id": "toolu_grep", "content": [{ "type": "text", "text": "src/sql.rs" }] }] } }),
                )),
            ),
            (
                "progress",
                Some(json!({ "content": r#"{"data":{"type":"bash_progress"}}"# }).to_string()),
            ),
            ("user_prompt", None),
        ]);
        let Children { rows, titles } = as_child_sessions(&rows, &spawns).unwrap();

        let child = Some("s~r2:toolu_task~r2".to_owned());
        assert_eq!(
            values(&rows, "session_id"),
            vec![
                child.clone(),
                child.clone(),
                child,
                Some("s~r2".into()),
                Some("s~r2".into())
            ]
        );
        assert_eq!(
            values(&rows, "parent_session_id")[..3],
            vec![Some("s~r2".to_owned()); 3]
        );
        assert_eq!(values(&rows, "parent_session_id")[3], None);
        assert_eq!(
            values(&rows, "name"),
            [
                "user_prompt",
                "Grep",
                "tool_result",
                "progress",
                "user_prompt"
            ]
            .map(|n| Some(n.to_owned()))
            .to_vec()
        );
        assert_eq!(values(&rows, "type")[1], Some("TOOL".to_owned()));
        assert_eq!(
            values(&rows, "correlation_id")[..3],
            [
                Some("toolu_task~r2".to_owned()),
                Some("toolu_grep~r2".to_owned()),
                Some("toolu_grep~r2".to_owned())
            ]
        );
        assert_eq!(
            values(&rows, "scope_name")[..3],
            vec![Some("Explore".to_owned()); 3]
        );
        assert_eq!(
            content(values(&rows, "input")[0].as_deref()),
            Some("Find where we parse SQL".to_owned())
        );
        assert_eq!(
            content(values(&rows, "output")[2].as_deref()),
            Some("src/sql.rs".to_owned())
        );
        assert_eq!(
            values(&rows, "provided_model_name")[1],
            Some("claude-haiku-4-5".to_owned())
        );
        assert_eq!(
            i64_values(column(&rows, "input_tokens").unwrap().as_ref()).unwrap(),
            vec![Some(0), Some(12), Some(0), None, None]
        );
        assert_eq!(
            titles,
            vec![Some("Find the parser".to_owned()), None, None, None, None]
        );
        let patched = json_object(values(&rows, "attributes")[1].as_deref());
        assert_eq!(patched.get("turn_type"), Some(&json!("tool_use")));
        assert_eq!(patched.get("repo_id"), Some(&json!("o/r")));
        assert_eq!(patched.get("agent_id"), Some(&json!("a1")));
    }

    #[test]
    fn leaves_batches_without_subagents_alone() {
        let rows = batch(&[
            ("user_prompt", None),
            ("progress", Some("not json".to_owned())),
        ]);
        let Children {
            rows: after,
            titles,
        } = as_child_sessions(&rows, &Spawns::default()).unwrap();
        assert_eq!(after, rows);
        assert_eq!(titles, vec![None, None]);
    }

    #[test]
    fn a_subagent_without_a_known_task_call_keeps_no_type() {
        let rows = batch(&[(
            "progress",
            Some(progress(
                json!({ "type": "user", "message": { "role": "user",
                "content": [{ "type": "text", "text": "Look around" }] } }),
            )),
        )]);
        let Children { rows, titles } = as_child_sessions(&rows, &Spawns::default()).unwrap();
        assert_eq!(
            values(&rows, "session_id"),
            vec![Some("s~r2:toolu_task~r2".to_owned())]
        );
        assert_eq!(values(&rows, "scope_name"), vec![None]);
        assert_eq!(titles, vec![None]);
    }
}
