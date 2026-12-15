//! The replay's sessions as the agents' own OpenTelemetry exporters: each pool session becomes the
//! OTLP log exports its agent sends to `/v1/logs`, with the switches the Setup page turns on.
//!
//! - Claude Code, with `OTEL_LOG_USER_PROMPTS` and `OTEL_LOG_TOOL_DETAILS`, exports `user_prompt`,
//!   `assistant_response`, an `api_request` with each model request's usage, and a `tool_result`
//!   once a tool returns, with its input and the sizes of its input and result but not the result.
//!   A subagent's events carry the parent's `session.id` and the subagent's `agent_id`. It exports
//!   every 5 s, its `OTEL_LOGS_EXPORT_INTERVAL` default.
//!   A prompt the user queues while a turn runs (`delivery.mode` `mid_turn`) keeps the turn's
//!   `prompt.id`.
//! - Codex, with `log_user_prompt` and `log_agent_responses`, exports `codex.user_prompt`, a
//!   `codex.agent_response` with the `turn.id` for each turn's final answer, its last reply, a
//!   `codex.sse_event` for each completed response with its usage, and `codex.tool_result` with
//!   the call's arguments and the start of its output, keyed by `conversation.id`. Its
//!   OpenTelemetry batch processor exports every second.
//!
//! Neither exports reasoning or a subagent's prompt, and neither sends the repository by default,
//! so the replay sends none of them. The pool's rows are normalized as `events` rows (`subagents`,
//! `events`) once, when the replay reads the pool, and cut to what the agent sends; each session's
//! records are then grouped into the exports its agent's schedule makes, at offsets from the
//! session's first event. Playing a session moves its records to the wall clock and gives its IDs
//! the player's suffix.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use arrow_array::cast::AsArray;
use arrow_array::types::Float64Type;
use arrow_array::{Array, RecordBatch, StringArray};
use chrono::{DateTime, SecondsFormat};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value as Any;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::resource::v1::Resource;
use serde_json::Value;
use uuid::Uuid;

use crate::arrow_util::{column, i64_values, strings};
use crate::engine::json_object;
use crate::events::{COMPACTION, PROMPT, QUEUED_PROMPT, RESPONSE, TOOL_CALL, TOOL_RESULT};

const S: i64 = 1_000_000_000;
/// The shortest a session lasts, so that a player never plays sessions without time between them.
const MIN_SESSION_NS: i64 = S;
/// Claude Code's limit on a content attribute, in UTF-16 code units
/// (`CLAUDE_CODE_OTEL_CONTENT_MAX_LENGTH`'s default).
const CLAUDE_CONTENT_UNITS: usize = 61_440;
/// How Claude Code cuts `tool_input`: each value to 512 characters, the whole to about 4 K.
const CLAUDE_INPUT_VALUE_CHARS: usize = 512;
const CLAUDE_INPUT_CHARS: usize = 4096;
/// The most of a reply `codex.agent_response` carries.
const CODEX_RESPONSE_BYTES: usize = 65_536;
/// The most of a tool's output `codex.tool_result` carries, Codex's `otel.tool_result.max_bytes`
/// default, and what it puts after a cut.
const CODEX_OUTPUT_BYTES: usize = 2048;
const CODEX_CUT: &str = "[... telemetry preview truncated ...]";
/// The attributes whose IDs each played session makes its own.
const ID_KEYS: [&str; 6] = [
    "session.id",
    "conversation.id",
    "parent.conversation.id",
    "prompt.id",
    "tool_use_id",
    "call_id",
];

/// The agent a session ran, which decides what it exports and how often.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Agent {
    ClaudeCode,
    Codex,
}

impl Agent {
    /// The agent of an `events` `agent` ID, if the replay plays it.
    fn of(id: &str) -> Option<Self> {
        match id {
            "claude_code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    /// How often its exporter sends what it gathered.
    fn every_ns(self) -> i64 {
        match self {
            Self::ClaudeCode => 5 * S,
            Self::Codex => S,
        }
    }

    fn service_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex_cli_rs",
        }
    }
}

/// One log record of a session, at its offset from the session's first event.
#[derive(Clone, Debug)]
struct Record {
    at: i64,
    record: LogRecord,
}

/// One export of a session: the records its exporter gathered since the last, sent at `at` from
/// the session's first event.
#[derive(Debug)]
pub struct Export {
    pub at: i64,
    resource: Arc<[KeyValue]>,
    records: Vec<Record>,
}

impl Export {
    pub fn records(&self) -> usize {
        self.records.len()
    }

    /// This export as a player sends it: the session's first event at `start_ns`, and its IDs
    /// followed by `suffix`.
    pub fn request(&self, start_ns: i64, suffix: &str) -> ExportLogsServiceRequest {
        let log_records = self
            .records
            .iter()
            .map(|record| {
                let at = (start_ns + record.at).max(0);
                let mut played = record.record.clone();
                played.time_unix_nano = at as u64;
                played.observed_time_unix_nano = at as u64;
                for pair in &mut played.attributes {
                    if pair.key == "event.timestamp" {
                        pair.value = Some(text(timestamp(at)));
                    } else if ID_KEYS.contains(&pair.key.as_str())
                        && let Some(AnyValue {
                            value: Some(Any::StringValue(id)),
                        }) = pair.value.as_mut()
                    {
                        id.push_str(suffix);
                    }
                }
                played
            })
            .collect();
        ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    attributes: self.resource.to_vec(),
                    ..Resource::default()
                }),
                scope_logs: vec![ScopeLogs {
                    log_records,
                    ..ScopeLogs::default()
                }],
                ..ResourceLogs::default()
            }],
        }
    }
}

/// A pool session as its agent exports it, and how long it lasts: until its last row or export,
/// whichever is later.
#[derive(Debug)]
pub struct SessionExports {
    pub exports: Vec<Export>,
    pub length_ns: i64,
}

#[cfg(test)]
impl SessionExports {
    /// Exports without records at these offsets, for testing how sessions are played.
    pub fn at(offsets: &[i64], length_ns: i64) -> Self {
        let resource: Arc<[KeyValue]> = Arc::new([]);
        let exports = offsets
            .iter()
            .map(|&at| Export {
                at,
                resource: Arc::clone(&resource),
                records: Vec::new(),
            })
            .collect();
        Self { exports, length_ns }
    }
}

/// Text cut to an agent's limit, and the length it had if it was cut.
struct Cut {
    text: String,
    cut_from: Option<usize>,
}

/// A pool row as `events` normalizes it, with its content already cut to what its agent sends.
struct Event {
    at: i64,
    row_id: i64,
    session_id: String,
    /// The ID Claude Code gave the subagent whose event this is, where the pool recorded it.
    agent_id: Option<String>,
    kind: String,
    model: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cost_usd: Option<f64>,
    duration_ms: Option<i64>,
    prompt: Option<Cut>,
    /// The prompt's length in characters, before any cut.
    prompt_chars: usize,
    response: Option<Cut>,
    response_chars: usize,
    tool_name: Option<String>,
    tool_call_id: Option<String>,
    tool_input: Option<String>,
    tool_input_bytes: Option<usize>,
    tool_output: Option<Cut>,
    tool_output_bytes: Option<usize>,
    tool_failed: Option<bool>,
    agent_type: Option<String>,
}

impl Event {
    fn has_usage(&self) -> bool {
        self.input_tokens.is_some() || self.output_tokens.is_some()
    }
}

/// The rows of one pool session that its agent exports, and what they say about the process
/// that ran it.
#[derive(Default)]
pub struct Process {
    agent: Option<Agent>,
    version: Option<String>,
    user: Option<String>,
    /// The offset of the session's last row, exported or not.
    last_row_ns: i64,
    events: Vec<Event>,
}

/// Adds `events`, the normalized rows of one scanned pool batch, to `processes`, by the pool
/// session (`sessions`) and row ID (`row_ids`) of each row.
pub fn gather(
    events: &RecordBatch,
    sessions: &[usize],
    row_ids: &[i64],
    processes: &mut Vec<Process>,
) -> Result<()> {
    let text = |name: &str| strings(column(events, name)?.as_ref());
    let int = |name: &str| i64_values(column(events, name)?.as_ref());
    let observed = int("observed_time")?;
    let (input_tokens, output_tokens, durations) = (
        int("input_tokens")?,
        int("output_tokens")?,
        int("duration_ms")?,
    );
    let costs = column(events, "cost_usd")?
        .as_primitive::<Float64Type>()
        .clone();
    let failed = column(events, "tool_failed")?.as_boolean().clone();
    let (session_ids, kinds, models) = (text("session_id")?, text("kind")?, text("model")?);
    let (prompts, responses) = (text("prompt_text")?, text("response_text")?);
    let (tool_names, tool_calls) = (text("tool_name")?, text("tool_call_id")?);
    let (tool_inputs, tool_outputs) = (text("tool_input")?, text("tool_output")?);
    let (agents, versions, agent_types) =
        (text("agent")?, text("agent_version")?, text("agent_type")?);
    let (users, attributes) = (text("user_id")?, text("attributes")?);
    for (row, (&session, &row_id)) in sessions.iter().zip(row_ids).enumerate() {
        let Some(at) = observed[row] else {
            continue;
        };
        if processes.len() <= session {
            processes.resize_with(session + 1, Process::default);
        }
        let process = &mut processes[session];
        process.last_row_ns = process.last_row_ns.max(at);
        if process.agent.is_none() {
            process.agent = value(&agents, row).as_deref().and_then(Agent::of);
        }
        for (fact, column) in [
            (&mut process.version, &versions),
            (&mut process.user, &users),
        ] {
            if fact.is_none() {
                *fact = value(column, row);
            }
        }
        let (Some(agent), Some(session_id), Some(kind)) =
            (process.agent, value(&session_ids, row), value(&kinds, row))
        else {
            continue;
        };
        let has_usage = input_tokens[row].is_some() || output_tokens[row].is_some();
        let is_exported = matches!(
            kind.as_str(),
            PROMPT | QUEUED_PROMPT | RESPONSE | TOOL_CALL | TOOL_RESULT | COMPACTION
        );
        if !is_exported && !has_usage {
            continue;
        }
        // A subagent's session is `<parent>:<call>`; the agent's own ID for it is in the row.
        let agent_id = session_id
            .contains(':')
            .then(|| json_object(attributes.is_valid(row).then(|| attributes.value(row))))
            .and_then(|attributes| match attributes.get("agent_id") {
                Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
                _ => None,
            });
        let prompt = value(&prompts, row);
        let response = value(&responses, row);
        let tool_input = value(&tool_inputs, row);
        let tool_output = value(&tool_outputs, row);
        process.events.push(Event {
            at,
            row_id,
            agent_id,
            kind,
            model: value(&models, row),
            input_tokens: input_tokens[row],
            output_tokens: output_tokens[row],
            cost_usd: costs.is_valid(row).then(|| costs.value(row)),
            duration_ms: durations[row],
            prompt_chars: prompt.as_ref().map_or(0, |p| p.chars().count()),
            prompt: prompt.map(|prompt| match agent {
                Agent::ClaudeCode => cut_units(prompt, CLAUDE_CONTENT_UNITS),
                Agent::Codex => Cut {
                    text: prompt,
                    cut_from: None,
                },
            }),
            response_chars: response.as_ref().map_or(0, |r| r.chars().count()),
            response: response.map(|response| match agent {
                Agent::ClaudeCode => cut_units(response, CLAUDE_CONTENT_UNITS),
                Agent::Codex => cut_bytes(response, CODEX_RESPONSE_BYTES, ""),
            }),
            tool_name: value(&tool_names, row),
            tool_call_id: value(&tool_calls, row),
            tool_input_bytes: tool_input.as_ref().map(String::len),
            tool_input: tool_input.map(|input| match agent {
                Agent::ClaudeCode => claude_tool_input(&input),
                Agent::Codex => input,
            }),
            tool_output_bytes: tool_output.as_ref().map(String::len),
            tool_output: match agent {
                Agent::ClaudeCode => None,
                Agent::Codex => tool_output.map(|o| cut_bytes(o, CODEX_OUTPUT_BYTES, CODEX_CUT)),
            },
            tool_failed: failed.is_valid(row).then(|| failed.value(row)),
            agent_type: value(&agent_types, row),
            session_id,
        });
    }
    Ok(())
}

/// `process`'s session as its agent exports it, or None for an agent the replay does not play or
/// a session it would export nothing of.
pub fn exports_of(mut process: Process) -> Option<SessionExports> {
    let agent = process.agent?;
    process.events.sort_by_key(|event| (event.at, event.row_id));
    let first = &process.events.first()?.session_id;
    let root = first
        .split_once(':')
        .map_or(first.as_str(), |(root, _)| root)
        .to_owned();
    let resource: Arc<[KeyValue]> = [
        Some(pair("service.name", text(agent.service_name()))),
        process
            .version
            .as_deref()
            .map(|version| pair("service.version", text(version))),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut builder = Builder {
        agent,
        root,
        subagents: subagent_ids(&process.events),
        process: &process,
        records: Vec::new(),
        sequence: 0,
        prompt_id: None,
        turn_id: None,
        last_replies: HashMap::new(),
        model: None,
    };
    let mut calls: HashMap<&str, &Event> = HashMap::new();
    for event in &process.events {
        builder.add(event, &mut calls);
    }
    builder.end_turns();
    // A turn's final answer goes out once the turn ended, behind records that came after it.
    builder.records.sort_by_key(|record| record.at);
    let every = agent.every_ns();
    let mut exports: Vec<Export> = Vec::new();
    for record in builder.records {
        let at = (record.at.max(0) + every - 1).div_euclid(every) * every;
        match exports.last_mut() {
            Some(export) if export.at == at => export.records.push(record),
            _ => exports.push(Export {
                at,
                resource: Arc::clone(&resource),
                records: vec![record],
            }),
        }
    }
    let last_export = exports.last()?.at;
    Some(SessionExports {
        exports,
        length_ns: process.last_row_ns.max(last_export).max(MIN_SESSION_NS),
    })
}

/// The agent's ID for each subagent session among `events`: the one the pool recorded on any of
/// its rows, else one made from the session, so all of a subagent's records name the same agent.
fn subagent_ids(events: &[Event]) -> HashMap<&str, String> {
    let mut ids: HashMap<&str, String> = HashMap::new();
    for event in events.iter().filter(|event| event.session_id.contains(':')) {
        match &event.agent_id {
            Some(id) => {
                ids.insert(&event.session_id, id.clone());
            }
            None => {
                ids.entry(&event.session_id)
                    .or_insert_with(|| format!("a{:016x}", fnv(&event.session_id)));
            }
        }
    }
    ids
}

/// The records of one session, in order.
struct Builder<'a> {
    agent: Agent,
    /// The top-level session: Claude Code's `session.id` for its subagents too.
    root: String,
    /// The agent's ID for each subagent, by the subagent's session.
    subagents: HashMap<&'a str, String>,
    process: &'a Process,
    records: Vec<Record>,
    /// Claude Code's `event.sequence`, which counts the process's events from 0.
    sequence: i64,
    /// Claude Code's `prompt.id` of the latest user prompt, which its later events repeat.
    prompt_id: Option<String>,
    /// Codex's `turn.id` of the top-level session's running turn.
    turn_id: Option<String>,
    /// Each Codex session's latest reply in its running turn: the turn's final answer once it
    /// ends.
    last_replies: HashMap<&'a str, &'a Event>,
    /// The model of the latest response, which Codex names on every event.
    model: Option<String>,
}

impl<'a> Builder<'a> {
    /// The agent's ID for the subagent whose event this is; none for the top-level session's.
    fn subagent(&self, event: &Event) -> Option<&str> {
        self.subagents
            .get(event.session_id.as_str())
            .map(String::as_str)
    }

    fn add(&mut self, event: &'a Event, calls: &mut HashMap<&'a str, &'a Event>) {
        if event.model.is_some() {
            self.model.clone_from(&event.model);
        }
        if event.has_usage() {
            self.usage(event);
        }
        match event.kind.as_str() {
            PROMPT | QUEUED_PROMPT if self.subagent(event).is_none() => self.prompt(event),
            RESPONSE if self.agent == Agent::Codex => {
                if event.response.is_some() {
                    self.last_replies.insert(&event.session_id, event);
                }
            }
            RESPONSE => self.response(event),
            TOOL_CALL => {
                if let Some(id) = event.tool_call_id.as_deref() {
                    calls.insert(id, event);
                }
            }
            TOOL_RESULT => {
                let call = event
                    .tool_call_id
                    .as_deref()
                    .and_then(|id| calls.remove(id));
                self.tool_result(event, call);
            }
            COMPACTION if self.agent == Agent::ClaudeCode => self.push(event, "compaction", vec![]),
            _ => {}
        }
    }

    fn prompt(&mut self, event: &Event) {
        let Some(prompt) = &event.prompt else {
            return;
        };
        let mut attributes = vec![pair("prompt_length", int(event.prompt_chars as i64))];
        match self.agent {
            Agent::ClaudeCode => {
                let queued = event.kind == QUEUED_PROMPT;
                if !queued || self.prompt_id.is_none() {
                    self.prompt_id = Some(Uuid::new_v4().to_string());
                }
                attributes.extend(content("prompt", prompt));
                if queued {
                    attributes.push(pair("delivery.mode", text("mid_turn")));
                }
            }
            Agent::Codex => {
                self.end_turn(&self.root.clone());
                self.turn_id = Some(Uuid::new_v4().to_string());
                attributes.push(pair("prompt", text(&prompt.text)));
            }
        }
        self.push(event, "user_prompt", attributes);
    }

    /// Codex's final answer of session `session_id`'s running turn, its last reply.
    fn end_turn(&mut self, session_id: &str) {
        let Some(reply) = self.last_replies.remove(session_id) else {
            return;
        };
        let turn_id = match self.subagent(reply) {
            None => self.turn_id.clone(),
            Some(_) => None,
        }
        .unwrap_or_else(|| Uuid::new_v4().to_string());
        self.final_answer(reply, &turn_id);
    }

    /// Every session's running turn ends with the replay.
    fn end_turns(&mut self) {
        let mut sessions: Vec<&str> = self.last_replies.keys().copied().collect();
        sessions.sort_unstable();
        for session in sessions {
            self.end_turn(session);
        }
    }

    /// Claude Code's `assistant_response`; Codex sends only a turn's final answer
    /// (`final_answer`).
    fn response(&mut self, event: &Event) {
        let Some(response) = &event.response else {
            return;
        };
        let mut attributes = vec![pair("response_length", int(event.response_chars as i64))];
        attributes.extend(content("response", response));
        attributes.extend(
            event
                .model
                .as_deref()
                .map(|model| pair("model", text(model))),
        );
        self.push(event, "assistant_response", attributes);
    }

    /// Codex's `agent_response` for `event`, the final answer of turn `turn_id`.
    fn final_answer(&mut self, event: &Event, turn_id: &str) {
        let Some(response) = &event.response else {
            return;
        };
        let kind = if self.subagent(event).is_some() {
            "subagent"
        } else {
            "main"
        };
        let attributes = vec![
            pair("agent.type", text(kind)),
            pair("turn.id", text(turn_id)),
            pair("response", text(&response.text)),
            pair("response_length", int(event.response_chars as i64)),
            pair("response_truncated", boolean(response.cut_from.is_some())),
        ];
        self.push(event, "agent_response", attributes);
    }

    /// A model request's usage, as the agent reports a completed request.
    fn usage(&mut self, event: &Event) {
        let attributes = match self.agent {
            Agent::ClaudeCode => [
                event
                    .model
                    .as_deref()
                    .map(|model| pair("model", text(model))),
                event.input_tokens.map(|n| pair("input_tokens", int(n))),
                event.output_tokens.map(|n| pair("output_tokens", int(n))),
                event.cost_usd.map(|cost| pair("cost_usd", float(cost))),
                event.duration_ms.map(|ms| pair("duration_ms", int(ms))),
                self.subagent(event)
                    .and(event.agent_type.as_deref())
                    .map(|name| pair("agent.name", text(name))),
            ]
            .into_iter()
            .flatten()
            .collect(),
            Agent::Codex => [
                Some(pair("event.kind", text("response.completed"))),
                event
                    .input_tokens
                    .map(|n| pair("input_token_count", text(n.to_string()))),
                event
                    .output_tokens
                    .map(|n| pair("output_token_count", text(n.to_string()))),
            ]
            .into_iter()
            .flatten()
            .collect(),
        };
        let name = match self.agent {
            Agent::ClaudeCode => "api_request",
            Agent::Codex => "sse_event",
        };
        self.push(event, name, attributes);
    }

    /// A tool's result, which the agent reports once, with what the tool was called with.
    fn tool_result(&mut self, event: &Event, call: Option<&Event>) {
        let duration = call.map(|call| (event.at - call.at).max(0) / 1_000_000);
        let succeeded = event.tool_failed.map(|failed| !failed);
        // The call names its tool; a subagent's result row is named `tool_result`, so its own name
        // counts only without a call.
        let name = call
            .and_then(|c| c.tool_name.as_deref())
            .or(event.tool_name.as_deref());
        let input = call.and_then(|call| call.tool_input.as_deref());
        let id = event.tool_call_id.as_deref();
        let mut attributes: Vec<KeyValue> = Vec::new();
        attributes.extend(name.map(|name| pair("tool_name", text(name))));
        match self.agent {
            Agent::ClaudeCode => {
                attributes.extend(id.map(|id| pair("tool_use_id", text(id))));
                attributes.extend(succeeded.map(|ok| pair("success", text(ok.to_string()))));
                attributes.extend(duration.map(|ms| pair("duration_ms", int(ms))));
                attributes.extend(input.map(|input| pair("tool_input", text(input))));
                let input_bytes = call.and_then(|call| call.tool_input_bytes);
                attributes
                    .extend(input_bytes.map(|n| pair("tool_input_size_bytes", int(n as i64))));
                let result_bytes = event.tool_output_bytes;
                attributes
                    .extend(result_bytes.map(|n| pair("tool_result_size_bytes", int(n as i64))));
            }
            Agent::Codex => {
                attributes.extend(id.map(|id| pair("call_id", text(id))));
                attributes.extend(duration.map(|ms| pair("duration_ms", int(ms))));
                attributes.extend(succeeded.map(|ok| pair("success", boolean(ok))));
                attributes.extend(input.map(|input| pair("arguments", text(input))));
                if let Some(output) = &event.tool_output {
                    attributes.push(pair("output", text(&output.text)));
                    attributes.push(pair("output_truncated", boolean(output.cut_from.is_some())));
                }
            }
        }
        self.push(event, "tool_result", attributes);
    }

    /// A record named `name` at `event`'s time: the attributes the agent puts on every event,
    /// then `specific`.
    fn push(&mut self, event: &Event, name: &str, specific: Vec<KeyValue>) {
        // Each play sets the timestamp.
        let mut attributes = vec![pair("event.timestamp", text(""))];
        let process = self.process;
        let body = match self.agent {
            Agent::ClaudeCode => {
                attributes.push(pair("event.name", text(name)));
                attributes.push(pair("event.sequence", int(self.sequence)));
                self.sequence += 1;
                attributes.push(pair("session.id", text(&self.root)));
                attributes.extend(self.subagent(event).map(|id| pair("agent_id", text(id))));
                attributes.extend(
                    self.prompt_id
                        .as_deref()
                        .map(|id| pair("prompt.id", text(id))),
                );
                attributes.extend(
                    process
                        .user
                        .as_deref()
                        .map(|user| pair("user.id", text(user))),
                );
                format!("claude_code.{name}")
            }
            Agent::Codex => {
                let name = format!("codex.{name}");
                attributes.push(pair("event.name", text(&name)));
                attributes.push(pair("conversation.id", text(&event.session_id)));
                if self.subagent(event).is_some() {
                    attributes.push(pair("parent.conversation.id", text(&self.root)));
                }
                attributes.push(pair("originator", text(Agent::Codex.service_name())));
                let version = process.version.as_deref();
                attributes.extend(version.map(|version| pair("app.version", text(version))));
                let user = process.user.as_deref();
                attributes.extend(user.map(|user| pair("user.account_id", text(user))));
                attributes.extend(
                    self.model
                        .as_deref()
                        .map(|model| pair("model", text(model))),
                );
                name
            }
        };
        attributes.extend(specific);
        self.records.push(Record {
            at: event.at,
            record: LogRecord {
                body: Some(text(body)),
                attributes,
                ..LogRecord::default()
            },
        });
    }
}

/// A Claude Code content attribute, and the two that say it was cut.
fn content(key: &str, value: &Cut) -> Vec<KeyValue> {
    let mut attributes = vec![pair(key, text(&value.text))];
    if let Some(length) = value.cut_from {
        attributes.push(pair(&format!("{key}_truncated"), boolean(true)));
        attributes.push(pair(&format!("{key}_original_length"), int(length as i64)));
    }
    attributes
}

/// `text` within `max_units` UTF-16 code units.
fn cut_units(text: String, max_units: usize) -> Cut {
    let units: usize = text.chars().map(char::len_utf16).sum();
    if units <= max_units {
        return Cut {
            text,
            cut_from: None,
        };
    }
    let mut used = 0;
    let kept: String = text
        .chars()
        .take_while(|c| {
            used += c.len_utf16();
            used <= max_units
        })
        .collect();
    Cut {
        text: kept,
        cut_from: Some(units),
    }
}

/// `text` within `max_bytes`, cut at a character boundary with `marker` after the cut.
fn cut_bytes(text: String, max_bytes: usize, marker: &str) -> Cut {
    if text.len() <= max_bytes {
        return Cut {
            text,
            cut_from: None,
        };
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Cut {
        text: format!("{}{marker}", &text[..end]),
        cut_from: Some(text.len()),
    }
}

/// A tool's input as Claude Code's `tool_input` carries it: each string value cut to 512
/// characters, and the whole to about 4 K.
fn claude_tool_input(input: &str) -> String {
    fn shorten(value: &mut Value) {
        match value {
            Value::String(text) if text.chars().count() > CLAUDE_INPUT_VALUE_CHARS => {
                *text = text.chars().take(CLAUDE_INPUT_VALUE_CHARS).collect();
            }
            Value::Array(values) => values.iter_mut().for_each(shorten),
            Value::Object(members) => members.values_mut().for_each(shorten),
            _ => {}
        }
    }
    let json = match serde_json::from_str::<Value>(input) {
        Ok(mut value) => {
            shorten(&mut value);
            value.to_string()
        }
        Err(_) => input.to_owned(),
    };
    json.chars().take(CLAUDE_INPUT_CHARS).collect()
}

/// FNV-1a: a stable hash for IDs the source lacks.
fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Row `i` of `array` as an owned string, or None when it is null.
fn value(array: &StringArray, i: usize) -> Option<String> {
    array.is_valid(i).then(|| array.value(i).to_owned())
}

fn timestamp(ns: i64) -> String {
    DateTime::from_timestamp_nanos(ns).to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn pair(key: &str, value: AnyValue) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(value),
        ..KeyValue::default()
    }
}

fn text(value: impl Into<String>) -> AnyValue {
    AnyValue {
        value: Some(Any::StringValue(value.into())),
    }
}

fn int(value: i64) -> AnyValue {
    AnyValue {
        value: Some(Any::IntValue(value)),
    }
}

fn float(value: f64) -> AnyValue {
    AnyValue {
        value: Some(Any::DoubleValue(value)),
    }
}

fn boolean(value: bool) -> AnyValue {
    AnyValue {
        value: Some(Any::BoolValue(value)),
    }
}

#[cfg(test)]
mod tests {
    use arrow_array::RecordBatch;

    use super::*;
    use crate::otlp;

    fn event(at: i64, session_id: &str, kind: &str) -> Event {
        Event {
            at,
            row_id: at,
            session_id: session_id.to_owned(),
            agent_id: None,
            kind: kind.to_owned(),
            model: None,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            duration_ms: None,
            prompt: None,
            prompt_chars: 0,
            response: None,
            response_chars: 0,
            tool_name: None,
            tool_call_id: None,
            tool_input: None,
            tool_input_bytes: None,
            tool_output: None,
            tool_output_bytes: None,
            tool_failed: None,
            agent_type: None,
        }
    }

    fn uncut(text: &str) -> Option<Cut> {
        Some(Cut {
            text: text.to_owned(),
            cut_from: None,
        })
    }

    /// A session that prompts, calls a tool, and reads its result, as `agent` ran it.
    fn session(agent: Agent) -> Process {
        let call = Event {
            tool_name: Some("Bash".to_owned()),
            tool_call_id: Some("call_1".to_owned()),
            tool_input: Some(r#"{"command":"cargo test"}"#.to_owned()),
            model: Some("model-a".to_owned()),
            input_tokens: Some(100),
            output_tokens: Some(20),
            ..event(2 * S, "s", TOOL_CALL)
        };
        let result = Event {
            tool_name: Some("Bash".to_owned()),
            tool_call_id: Some("call_1".to_owned()),
            tool_failed: Some(false),
            tool_output: uncut("ok"),
            tool_output_bytes: Some(2),
            ..event(7 * S, "s", TOOL_RESULT)
        };
        Process {
            agent: Some(agent),
            version: Some("1.0".to_owned()),
            user: Some("u".to_owned()),
            last_row_ns: 8 * S,
            events: vec![
                Event {
                    prompt: uncut("fix the tests"),
                    prompt_chars: 13,
                    ..event(0, "s", PROMPT)
                },
                call,
                result,
            ],
        }
    }

    fn texts(rows: &RecordBatch, name: &str) -> Vec<Option<String>> {
        let values = strings(column(rows, name).unwrap().as_ref()).unwrap();
        values.iter().map(|v| v.map(str::to_owned)).collect()
    }

    /// Every row the backend stores from `session`'s exports, played from `start` as `~r`.
    fn stored(session: SessionExports, start: i64) -> Vec<RecordBatch> {
        session
            .exports
            .iter()
            .map(|export| otlp::rows(&export.request(start, "~r"), 0).unwrap())
            .collect()
    }

    #[test]
    fn claude_code_exports_every_five_seconds_without_tool_output() {
        let session = exports_of(session(Agent::ClaudeCode)).unwrap();
        let offsets: Vec<i64> = session.exports.iter().map(|e| e.at).collect();
        assert_eq!(offsets, [0, 5 * S, 10 * S]);
        assert_eq!(session.length_ns, 10 * S);
        let batches = stored(session, 1_000 * S);
        let kinds: Vec<Vec<Option<String>>> = batches.iter().map(|b| texts(b, "kind")).collect();
        assert_eq!(
            kinds,
            [
                vec![Some(PROMPT.to_owned())],
                vec![Some("api_request".to_owned())],
                vec![Some(TOOL_RESULT.to_owned())],
            ]
        );
        let result = &batches[2];
        assert_eq!(texts(result, "session_id"), [Some("s~r".to_owned())]);
        assert_eq!(texts(result, "tool_name"), [Some("Bash".to_owned())]);
        assert_eq!(texts(result, "tool_output"), [None]);
        assert_eq!(
            texts(result, "tool_input"),
            [Some(r#"{"command":"cargo test"}"#.to_owned())]
        );
        assert_eq!(
            texts(&batches[0], "prompt_text"),
            [Some("fix the tests".to_owned())]
        );
        assert_eq!(
            texts(&batches[0], "agent"),
            [Some("claude_code".to_owned())]
        );
    }

    #[test]
    fn codex_exports_every_second_with_the_start_of_tool_output() {
        let session = exports_of(session(Agent::Codex)).unwrap();
        let offsets: Vec<i64> = session.exports.iter().map(|e| e.at).collect();
        assert_eq!(offsets, [0, 2 * S, 7 * S]);
        let batches = stored(session, 1_000 * S);
        let result = &batches[2];
        assert_eq!(texts(result, "session_id"), [Some("s~r".to_owned())]);
        assert_eq!(texts(result, "tool_output"), [Some("ok".to_owned())]);
        assert_eq!(texts(&batches[0], "agent"), [Some("codex".to_owned())]);
        let tokens = i64_values(column(&batches[1], "input_tokens").unwrap().as_ref()).unwrap();
        assert_eq!(tokens, [Some(100)]);
    }

    #[test]
    fn a_queued_prompt_keeps_its_turn_and_codex_sends_each_turns_last_reply() {
        let events = || {
            let prompt = |at, kind| Event {
                prompt: uncut("go"),
                prompt_chars: 2,
                ..event(at, "s", kind)
            };
            let reply = |at, text: &str| Event {
                response: uncut(text),
                response_chars: text.len(),
                ..event(at, "s", RESPONSE)
            };
            vec![
                prompt(0, PROMPT),
                reply(S, "looking"),
                reply(2 * S, "done"),
                prompt(3 * S, QUEUED_PROMPT),
                prompt(4 * S, PROMPT),
                reply(5 * S, "again"),
            ]
        };
        let play = |agent| {
            let process = Process {
                agent: Some(agent),
                last_row_ns: 6 * S,
                events: events(),
                ..Process::default()
            };
            stored(exports_of(process).unwrap(), 1_000 * S)
        };
        // Each stored row's `prompt_id` and `column`, where its `kind` is `kind`.
        let of_kind = |batches: &[RecordBatch], kind: &str, column: &str| {
            batches
                .iter()
                .flat_map(|b| {
                    let ids = texts(b, "prompt_id");
                    let values = texts(b, column);
                    let kinds = texts(b, "kind");
                    (0..b.num_rows())
                        .filter(|&i| kinds[i].as_deref() == Some(kind))
                        .map(|i| (ids[i].clone(), values[i].clone()))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        let prompts = of_kind(&play(Agent::ClaudeCode), PROMPT, "prompt_text");
        assert_eq!(prompts.len(), 3);
        assert_eq!(prompts[0].0, prompts[1].0);
        assert_ne!(prompts[1].0, prompts[2].0);
        let replies = of_kind(&play(Agent::Codex), RESPONSE, "response_text");
        let texts: Vec<Option<&str>> = replies.iter().map(|(_, text)| text.as_deref()).collect();
        assert_eq!(texts, [Some("done"), Some("again")]);
        assert!(replies[0].0.is_some() && replies[0].0 != replies[1].0);
    }

    #[test]
    fn a_subagent_keeps_one_session_and_its_type() {
        // Only the subagent's later row records Claude Code's ID for it.
        let call = Event {
            tool_name: Some("Read".to_owned()),
            tool_call_id: Some("call_1".to_owned()),
            model: Some("model-a".to_owned()),
            input_tokens: Some(10),
            output_tokens: Some(2),
            agent_type: Some("Explore".to_owned()),
            ..event(0, "s:task_1", TOOL_CALL)
        };
        // The replay names a subagent's result rows `tool_result`, not after their tool.
        let result = Event {
            agent_id: Some("a1".to_owned()),
            tool_name: Some("tool_result".to_owned()),
            tool_call_id: Some("call_1".to_owned()),
            tool_failed: Some(false),
            ..event(S, "s:task_1", TOOL_RESULT)
        };
        let process = Process {
            agent: Some(Agent::ClaudeCode),
            last_row_ns: S,
            events: vec![call, result],
            ..Process::default()
        };
        let batches = stored(exports_of(process).unwrap(), 1_000 * S);
        let column = |name| {
            batches
                .iter()
                .flat_map(|b| texts(b, name))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            column("session_id"),
            [Some("s~r:a1".to_owned()), Some("s~r:a1".to_owned())]
        );
        assert_eq!(
            column("kind"),
            [Some("api_request".to_owned()), Some(TOOL_RESULT.to_owned())]
        );
        assert_eq!(column("tool_name")[1], Some("Read".to_owned()));
        assert_eq!(column("agent_type")[0], Some("Explore".to_owned()));
    }

    #[test]
    fn long_text_is_cut_as_each_agent_cuts_it() {
        let long = "é".repeat(CLAUDE_CONTENT_UNITS + 10);
        let cut = cut_units(long.clone(), CLAUDE_CONTENT_UNITS);
        assert_eq!(cut.text.chars().count(), CLAUDE_CONTENT_UNITS);
        assert_eq!(cut.cut_from, Some(CLAUDE_CONTENT_UNITS + 10));
        let cut = cut_bytes(long, CODEX_OUTPUT_BYTES + 1, CODEX_CUT);
        assert_eq!(
            cut.text,
            format!("{}{CODEX_CUT}", "é".repeat(CODEX_OUTPUT_BYTES / 2))
        );
        let input = format!(r#"{{"content":"{}"}}"#, "x".repeat(600));
        assert_eq!(
            claude_tool_input(&input),
            format!(
                r#"{{"content":"{}"}}"#,
                "x".repeat(CLAUDE_INPUT_VALUE_CHARS)
            )
        );
    }
}
