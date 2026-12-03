//! Rollups: what the Live, Sessions and Insights pages read instead of every row.
//!
//! After each fold of `observations_live`, the roller reads the rows of the batches folded since
//! it last looked and appends two small tables:
//!
//! - `activity_rollup`: per batch, second and kind of event, how many events and tokens came.
//! - `session_rollup`: per batch and session, its counts, when its events came, the latest state
//!   its events put it in, its title and first prompt, and its outcome once it ended.
//!
//! With the pool's vectors it also appends the embeddings of the replayed prompts and sessions to
//! `prompt_vectors` and `session_vectors` (see `vectors`).
//!
//! Pages read these instead of the rows themselves, so what a page reads grows with the seconds
//! and sessions it shows, not with the events. The roller starts after the newest batch folded
//! when it starts: a restart leaves a gap that passes out of the pages' windows rather than a
//! backlog to catch up on, and since it only rolls batches folded after it started, it never
//! rolls a batch twice.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use arrow_array::cast::AsArray;
use arrow_array::{
    Array, ArrayRef, Float64Array, Int64Array, RecordBatch, StringArray, TimestampNanosecondArray,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use spiral::{Client, ScanOptions, Table, expr};

use crate::arrow_util::{batch_bytes, column, i64_values, read_all, strings};
use crate::engine::{FoldStatus, json_object};
use crate::insights::is_failure;
use crate::log;
use crate::outcomes::{brief, is_session_span};
use crate::platform::{
    ACTIVITY, LIVE, PROMPT_VECTORS, SESSION_VECTORS, SESSIONS, has_table, main_head,
};
use crate::reads::{expression, named};
use crate::role::ingest;
use crate::slices::{MAX_BYTES, RECORD_BATCH_BYTES, record_batches};
use crate::vectors::{PoolVectors, prompt_vectors_schema, prompts_of, session_vectors_schema};

/// How often the roller looks whether folds have reached new batches.
const ROLL_CHECK: Duration = Duration::from_secs(5);
/// How long the roller waits to read the pool's vectors again after it could not.
const VECTOR_RETRY: Duration = Duration::from_secs(60);
/// The tables the roller appends to, in the order of its progress entries.
const OUTPUTS: [&str; 4] = [ACTIVITY, SESSIONS, PROMPT_VECTORS, SESSION_VECTORS];
/// The most batches one read of the live table covers: half a minute at the replay's 10 s
/// interval. A read decodes every row's output to find failed tools, and the replayer's memory
/// holds the pool too: at 5,000 sessions, reads of 9 batches at a time grew it by 3 GB a minute.
const BATCHES_PER_READ: i64 = 3;
/// How much of a prompt a rollup keeps; the app shows a prompt's first line.
const PROMPT_CHARS: usize = 600;
/// Slash commands that only operate the harness, unless they pass arguments: as the app's
/// `isBoilerplate` lists them.
const UTILITY_COMMANDS: [&str; 11] = [
    "/model", "/clear", "/compact", "/config", "/cost", "/help", "/login", "/logout", "/status",
    "/resume", "/exit",
];
/// Context a harness injects ahead of the user's words, as tags that open a prompt.
const INJECTED_TAGS: [&str; 5] = [
    "recommended_plugins",
    "environment_context",
    "instructions",
    "user_instructions",
    "system-reminder",
];

/// What an event says about its session's work.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Kind {
    /// The user asked something.
    Prompt,
    /// The model reasoned.
    Thinking,
    /// The model answered.
    Reply,
    /// A tool started.
    Tool,
    /// A tool returned.
    Result,
    /// A tool failed.
    Error,
    /// Anything else: harness bookkeeping, attachments, streamed output.
    Other,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Thinking => "thinking",
            Self::Reply => "reply",
            Self::Tool => "tool",
            Self::Result => "result",
            Self::Error => "error",
            Self::Other => "other",
        }
    }

    fn of(
        event_type: Option<&str>,
        name: Option<&str>,
        event_name: Option<&str>,
        failed: bool,
    ) -> Self {
        if event_type == Some("TOOL") {
            Self::Tool
        } else if event_name == Some("tool_result") {
            if failed { Self::Error } else { Self::Result }
        } else {
            match name {
                Some("user_prompt") => Self::Prompt,
                Some("assistant_thinking" | "other:codex_reasoning_block") => Self::Thinking,
                Some("assistant_response") => Self::Reply,
                _ => Self::Other,
            }
        }
    }
}

/// Whether a prompt is harness context or a utility command rather than what the user asked for,
/// as the app's `isBoilerplate` reads it.
fn is_boilerplate(prompt: &str) -> bool {
    let lower = prompt.trim_start().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('<') {
        let tag: &str = rest
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .next()
            .unwrap_or_default();
        let injected = INJECTED_TAGS.contains(&tag)
            || tag
                .strip_prefix("local-command-")
                .is_some_and(|name| !name.is_empty());
        if injected && rest[tag.len()..].starts_with('>') {
            return true;
        }
    }
    if ["# agents.md", "# claude.md", "caveat: the messages below"]
        .iter()
        .any(|opening| lower.starts_with(opening))
    {
        return true;
    }
    match tagged(prompt, "command-name") {
        Some(command) => {
            let args = tagged(prompt, "command-args").unwrap_or_default();
            args.trim().is_empty() && UTILITY_COMMANDS.contains(&command.trim())
        }
        None => false,
    }
}

/// The text between `<tag>` and `</tag>`.
fn tagged<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let start = text.find(&format!("<{tag}>"))? + tag.len() + 2;
    let end = text[start..].find(&format!("</{tag}>"))? + start;
    Some(&text[start..end])
}

fn cut(text: &str) -> String {
    text.char_indices()
        .nth(PROMPT_CHARS)
        .map_or(text, |(end, _)| &text[..end])
        .to_owned()
}

/// A session's events in one batch, rolled up.
#[derive(Clone, Debug, Default, PartialEq)]
struct SessionBatch {
    parent_session_id: Option<String>,
    source_session_id: Option<String>,
    agent_type: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    repo_id: Option<String>,
    user_id: Option<String>,
    first_at: i64,
    last_at: i64,
    /// The newest event that tells what the session is doing, and its kind.
    state: Option<(i64, Kind)>,
    events: i64,
    tool_calls: i64,
    llm_turns: i64,
    errors: i64,
    input_tokens: i64,
    output_tokens: i64,
    /// The first prompt that states what the user wants, and when it came.
    prompt: Option<(i64, String)>,
    /// The newest title, and when it came.
    ai_title: Option<(i64, String)>,
    ended_at: Option<i64>,
    success: Option<f64>,
    persona: Option<String>,
    agent_share: Option<f64>,
}

fn keep_max(slot: &mut Option<String>, value: Option<&str>) {
    if let Some(value) = value.filter(|v| !v.is_empty())
        && slot.as_deref().is_none_or(|current| value > current)
    {
        *slot = Some(value.to_owned());
    }
}

fn keep_min(slot: &mut Option<String>, value: Option<&str>) {
    if let Some(value) = value.filter(|v| !v.is_empty())
        && slot.as_deref().is_none_or(|current| value < current)
    {
        *slot = Some(value.to_owned());
    }
}

/// The two rollups of some batches of the live table.
#[derive(Debug)]
pub struct Rolled {
    pub activity: RecordBatch,
    pub sessions: RecordBatch,
}

fn batches_after(rows: &RecordBatch, after: i64) -> Result<RecordBatch> {
    let batches = i64_values(column(rows, "batch_seq")?.as_ref())?;
    let keep: arrow_array::BooleanArray = batches
        .iter()
        .map(|b| Some(b.is_some_and(|b| b > after)))
        .collect();
    Ok(arrow_select::filter::filter_record_batch(rows, &keep)?)
}

pub fn activity_schema() -> SchemaRef {
    let time = DataType::Timestamp(TimeUnit::Nanosecond, None);
    Arc::new(Schema::new(vec![
        Field::new("batch_seq", DataType::Int64, false),
        Field::new("second", time, false),
        Field::new("kind", DataType::Utf8, false),
        Field::new("events", DataType::Int64, false),
        Field::new("tokens", DataType::Int64, false),
    ]))
}

pub fn sessions_schema() -> SchemaRef {
    let time = DataType::Timestamp(TimeUnit::Nanosecond, None);
    let text = |name: &str| Field::new(name, DataType::Utf8, true);
    let count = |name: &str| Field::new(name, DataType::Int64, false);
    Arc::new(Schema::new(vec![
        Field::new("batch_seq", DataType::Int64, false),
        Field::new("session_id", DataType::Utf8, false),
        text("parent_session_id"),
        text("source_session_id"),
        text("agent_type"),
        text("harness"),
        text("model"),
        text("repo_id"),
        text("user_id"),
        Field::new("first_at", time.clone(), false),
        Field::new("last_at", time.clone(), false),
        // The newest state, first prompt and newest title, each led by the time it came as 20
        // digits of nanoseconds (see `timed`): over any batches, an aggregate's max finds the
        // latest state and title, and its min the first prompt.
        text("state"),
        count("events"),
        count("tool_calls"),
        count("llm_turns"),
        count("errors"),
        count("input_tokens"),
        count("output_tokens"),
        text("prompt"),
        text("ai_title"),
        Field::new("ended_at", time, true),
        Field::new("success", DataType::Float64, true),
        text("persona"),
        Field::new("agent_share", DataType::Float64, true),
    ]))
}

/// `text` led by `at` as 20 digits of nanoseconds, so that values sort by when they came.
pub fn timed(at: i64, text: &str) -> String {
    format!("{:020}{text}", at.max(0))
}

/// A value `timed` made: when it came, and its text.
pub fn untimed(value: &str) -> (i64, &str) {
    let (at, text) = value.split_at(value.len().min(20));
    (at.parse().unwrap_or(0), text)
}

/// The state column's value for an event of `kind` at `at`.
pub fn state_value(at: i64, kind: Kind) -> String {
    timed(at, kind.name())
}

/// Row `i` of `array`, unless it is null.
fn value(array: &StringArray, i: usize) -> Option<&str> {
    (!array.is_null(i)).then(|| array.value(i))
}

/// Rolls up `rows` of the live table, which hold the columns `read_live` reads, and the session
/// spans' outcomes by session: when the session ended and the span's attributes.
fn roll(
    rows: &RecordBatch,
    outcomes: &HashMap<String, (i64, Map<String, Value>)>,
) -> Result<Rolled> {
    let get = |name: &str| strings(column(rows, name)?.as_ref());
    let batches = i64_values(column(rows, "batch_seq")?.as_ref())?;
    let sessions = get("session_id")?;
    let (parents, sources, scopes, services, models, repos, users) = (
        get("parent_session_id")?,
        get("source_session_id")?,
        get("scope_name")?,
        get("service_name")?,
        get("provided_model_name")?,
        get("repo_id")?,
        get("user_id")?,
    );
    let (types, names, event_names, prompts, titles) = (
        get("type")?,
        get("name")?,
        get("event_name")?,
        get("prompt_text")?,
        get("ai_title")?,
    );
    let observed = i64_values(column(rows, "observed_time")?.as_ref())?;
    let input_tokens = i64_values(column(rows, "input_tokens")?.as_ref())?;
    let output_tokens = i64_values(column(rows, "output_tokens")?.as_ref())?;
    let failed = column(rows, "failed")?.as_boolean().clone();

    let mut by_session: HashMap<(i64, String), SessionBatch> = HashMap::new();
    let mut activity: HashMap<(i64, i64, Kind), (i64, i64)> = HashMap::new();
    for i in 0..rows.num_rows() {
        let (Some(batch), Some(at), Some(session)) = (batches[i], observed[i], value(&sessions, i))
        else {
            continue;
        };
        let kind = Kind::of(
            value(&types, i),
            value(&names, i),
            value(&event_names, i),
            failed.is_valid(i) && failed.value(i),
        );
        let tokens_in = input_tokens[i].unwrap_or(0);
        let tokens_out = output_tokens[i].unwrap_or(0);
        let second = at.div_euclid(1_000_000_000) * 1_000_000_000;
        let cell = activity.entry((batch, second, kind)).or_default();
        cell.0 += 1;
        cell.1 += tokens_in + tokens_out;

        let s = by_session
            .entry((batch, session.to_owned()))
            .or_insert_with(|| SessionBatch {
                first_at: at,
                last_at: at,
                ..SessionBatch::default()
            });
        keep_max(&mut s.parent_session_id, value(&parents, i));
        keep_max(&mut s.source_session_id, value(&sources, i));
        keep_max(&mut s.agent_type, value(&scopes, i));
        // A session's rows name one harness, or "unknown", which sorts after every name.
        keep_min(&mut s.harness, value(&services, i));
        keep_max(&mut s.model, value(&models, i));
        keep_max(&mut s.repo_id, value(&repos, i));
        keep_max(&mut s.user_id, value(&users, i));
        s.first_at = s.first_at.min(at);
        s.last_at = s.last_at.max(at);
        if kind != Kind::Other && s.state.is_none_or(|(when, _)| at >= when) {
            s.state = Some((at, kind));
        }
        s.events += 1;
        s.tool_calls += i64::from(kind == Kind::Tool);
        s.llm_turns += i64::from(kind == Kind::Reply);
        s.errors += i64::from(kind == Kind::Error);
        s.input_tokens += tokens_in;
        s.output_tokens += tokens_out;
        if let Some(prompt) =
            value(&prompts, i).filter(|p| !p.trim().is_empty() && !is_boilerplate(p))
            && s.prompt.as_ref().is_none_or(|(when, _)| at < *when)
        {
            s.prompt = Some((at, cut(prompt)));
        }
        if let Some(title) = value(&titles, i).filter(|t| !t.trim().is_empty())
            && s.ai_title.as_ref().is_none_or(|(when, _)| at >= *when)
        {
            s.ai_title = Some((at, title.to_owned()));
        }
    }
    for ((_, session), s) in &mut by_session {
        if let Some((ended_at, attributes)) = outcomes.get(session)
            && s.first_at <= *ended_at
            && *ended_at <= s.last_at
        {
            let [success, persona, agent_share] = brief(attributes);
            s.ended_at = Some(*ended_at);
            s.success = success.as_f64();
            s.persona = persona.as_str().map(str::to_owned);
            s.agent_share = agent_share.as_f64();
        }
    }
    Ok(Rolled {
        activity: activity_batch(activity)?,
        sessions: sessions_batch(by_session)?,
    })
}

fn activity_batch(activity: HashMap<(i64, i64, Kind), (i64, i64)>) -> Result<RecordBatch> {
    let mut cells: Vec<_> = activity.into_iter().collect();
    cells.sort_unstable_by_key(|(key, _)| *key);
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from_iter_values(
            cells.iter().map(|((b, _, _), _)| *b),
        )),
        Arc::new(TimestampNanosecondArray::from_iter_values(
            cells.iter().map(|((_, s, _), _)| *s),
        )),
        Arc::new(StringArray::from_iter_values(
            cells.iter().map(|((_, _, k), _)| k.name()),
        )),
        Arc::new(Int64Array::from_iter_values(
            cells.iter().map(|(_, (e, _))| *e),
        )),
        Arc::new(Int64Array::from_iter_values(
            cells.iter().map(|(_, (_, t))| *t),
        )),
    ];
    Ok(RecordBatch::try_new(activity_schema(), columns)?)
}

fn sessions_batch(by_session: HashMap<(i64, String), SessionBatch>) -> Result<RecordBatch> {
    let mut rows: Vec<_> = by_session.into_iter().collect();
    rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let text = |f: &dyn Fn(&SessionBatch) -> Option<&str>| -> ArrayRef {
        Arc::new(rows.iter().map(|(_, s)| f(s)).collect::<StringArray>())
    };
    let count = |f: &dyn Fn(&SessionBatch) -> i64| -> ArrayRef {
        Arc::new(Int64Array::from_iter_values(rows.iter().map(|(_, s)| f(s))))
    };
    let time = |f: &dyn Fn(&SessionBatch) -> Option<i64>| -> ArrayRef {
        Arc::new(
            rows.iter()
                .map(|(_, s)| f(s))
                .collect::<TimestampNanosecondArray>(),
        )
    };
    let real = |f: &dyn Fn(&SessionBatch) -> Option<f64>| -> ArrayRef {
        Arc::new(rows.iter().map(|(_, s)| f(s)).collect::<Float64Array>())
    };
    let states: Vec<Option<String>> = rows
        .iter()
        .map(|(_, s)| s.state.map(|(at, kind)| state_value(at, kind)))
        .collect();
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from_iter_values(
            rows.iter().map(|((b, _), _)| *b),
        )),
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|((_, id), _)| id.as_str()),
        )),
        text(&|s| s.parent_session_id.as_deref()),
        text(&|s| s.source_session_id.as_deref()),
        text(&|s| s.agent_type.as_deref()),
        text(&|s| s.harness.as_deref()),
        text(&|s| s.model.as_deref()),
        text(&|s| s.repo_id.as_deref()),
        text(&|s| s.user_id.as_deref()),
        time(&|s| Some(s.first_at)),
        time(&|s| Some(s.last_at)),
        Arc::new(states.iter().map(Option::as_deref).collect::<StringArray>()),
        count(&|s| s.events),
        count(&|s| s.tool_calls),
        count(&|s| s.llm_turns),
        count(&|s| s.errors),
        count(&|s| s.input_tokens),
        count(&|s| s.output_tokens),
        Arc::new(
            rows.iter()
                .map(|(_, s)| s.prompt.as_ref().map(|(at, p)| timed(*at, p)))
                .collect::<StringArray>(),
        ),
        Arc::new(
            rows.iter()
                .map(|(_, s)| s.ai_title.as_ref().map(|(at, t)| timed(*at, t)))
                .collect::<StringArray>(),
        ),
        time(&|s| s.ended_at),
        real(&|s| s.success),
        text(&|s| s.persona.as_deref()),
        real(&|s| s.agent_share),
    ];
    Ok(RecordBatch::try_new(sessions_schema(), columns)?)
}

/// The rollups of batches `(from, to]` of the live table, and their user prompts (see `vectors`).
async fn read_live(live: &Table, from: i64, to: i64) -> Result<(Rolled, RecordBatch)> {
    let in_range = || {
        expr::and(
            expr::gt(expr::col("batch_seq"), expr::lit(from)),
            expr::lt_eq(expr::col("batch_seq"), expr::lit(to)),
        )
    };
    let mut projection = [
        "batch_seq",
        "session_id",
        "parent_session_id",
        "source_session_id",
        "scope_name",
        "service_name",
        "provided_model_name",
        "repo_id",
        "user_id",
        "observed_time",
        "type",
        "name",
        "event_name",
        "input_tokens",
        "output_tokens",
        "prompt_text",
        "ai_title",
        "session_seq",
    ]
    .into_iter()
    .map(|name| named(name, expr::col(name)))
    .collect::<Result<Vec<_>>>()?;
    projection.push(named(
        "failed",
        expr::and(
            expr::eq(expr::col("event_name"), expr::lit("tool_result")),
            is_failure(),
        ),
    )?);
    let rows = live.scan(ScanOptions {
        projection: Some(projection),
        filter: Some(expression(in_range())?),
        ..ScanOptions::default()
    });
    let spans = live.scan(ScanOptions {
        columns: Some(
            ["session_id", "observed_time", "attributes"]
                .map(str::to_owned)
                .to_vec(),
        ),
        filter: Some(expression(expr::and(in_range(), is_session_span()))?),
        ..ScanOptions::default()
    });
    let (rows, spans) = tokio::try_join!(async { read_all(rows.await?).await }, async {
        read_all(spans.await?).await
    })?;
    let mut outcomes = HashMap::new();
    let span_sessions = strings(column(&spans, "session_id")?.as_ref())?;
    let span_times = i64_values(column(&spans, "observed_time")?.as_ref())?;
    let attributes = strings(column(&spans, "attributes")?.as_ref())?;
    for (i, ended_at) in span_times.into_iter().enumerate() {
        if let Some(ended_at) = ended_at
            && !span_sessions.is_null(i)
        {
            let parsed = json_object((!attributes.is_null(i)).then(|| attributes.value(i)));
            outcomes.insert(span_sessions.value(i).to_owned(), (ended_at, parsed));
        }
    }
    Ok((roll(&rows, &outcomes)?, prompts_of(&rows)?))
}

/// Rolls the batches folds reach after it starts into the rollup and vector tables, until the
/// task is aborted.
pub async fn run_roller(client: Client, project: String, folds: Arc<Mutex<Option<FoldStatus>>>) {
    // The newest batch each output table holds, in `OUTPUTS` order: each moves on as soon as a
    // segment of it is stored, so a step that fails part way repeats nothing it stored.
    let mut rolled: Option<[i64; 4]> = None;
    // The pool's vectors, once they load and both vector tables exist; until then the vector
    // tables skip batches, as a restart skips them.
    let mut vectors: Option<PoolVectors> = None;
    let mut next_load = Instant::now();
    loop {
        tokio::time::sleep(ROLL_CHECK).await;
        if vectors.is_none() && Instant::now() >= next_load {
            match load_vectors(&client, &project).await {
                Ok(loaded) => {
                    let (prompts, sessions) = loaded.size();
                    log!(
                        "roller: holds the pool's vectors of {prompts} prompts and {sessions} sessions"
                    );
                    vectors = Some(loaded);
                }
                Err(error) => {
                    log!("roller: the vector tables wait: {error:#}");
                    next_load = Instant::now() + VECTOR_RETRY;
                }
            }
        }
        let status = *folds.lock();
        let Some(folded) = status.and_then(|status| status.batch) else {
            continue;
        };
        let at = rolled.get_or_insert_with(|| {
            log!("roller: starts after batch {folded}");
            [folded; 4]
        });
        if at.iter().any(|&batch| batch < folded)
            && let Err(error) = roll_next(&client, &project, at, folded, vectors.as_ref()).await
        {
            let message: String = format!("{error:#}").chars().take(300).collect();
            log!("roller: {message}");
        }
    }
}

/// The pool's vectors, when both vector tables exist to take the rows made from them.
async fn load_vectors(client: &Client, project: &str) -> Result<PoolVectors> {
    let head = main_head(client, project).await?;
    for table in [PROMPT_VECTORS, SESSION_VECTORS] {
        if !has_table(&head, table).await? {
            bail!("{table} does not exist yet; `setup` creates it");
        }
    }
    PoolVectors::load(client, project).await
}

/// Rolls the batches after `at` up to `folded`, at most `BATCHES_PER_READ` of them, moving each
/// table's entry of `at` on as it stores them.
async fn roll_next(
    client: &Client,
    project: &str,
    at: &mut [i64; 4],
    folded: i64,
    vectors: Option<&PoolVectors>,
) -> Result<()> {
    let head = main_head(client, project).await?;
    let from = at.iter().copied().min().unwrap_or(folded);
    let to = folded.min(from + BATCHES_PER_READ);
    let (rolled_up, prompts) = read_live(&head.table(LIVE).await?, from, to).await?;
    let (prompt_vectors, session_vectors) = match vectors {
        Some(vectors) => vectors.rows(&prompts)?,
        None => (
            RecordBatch::new_empty(prompt_vectors_schema()),
            RecordBatch::new_empty(session_vectors_schema()),
        ),
    };
    let outputs = [
        &rolled_up.activity,
        &rolled_up.sessions,
        &prompt_vectors,
        &session_vectors,
    ];
    for (i, rows) in outputs.into_iter().enumerate() {
        let pending = batches_after(rows, at[i])?;
        if pending.num_rows() > 0 {
            let table = head.table(OUTPUTS[i]).await?;
            for segment in segments(&pending)? {
                ingest(&table, &segment).await?;
                at[i] = at[i].max(newest_batch_of(&segment)?);
            }
        }
        at[i] = at[i].max(to);
    }
    log!(
        "roller: rolled batches {}..={to}: {} activity cells, {} session rows, {} prompt vectors, \
         {} session vectors",
        from + 1,
        rolled_up.activity.num_rows(),
        rolled_up.sessions.num_rows(),
        prompt_vectors.num_rows(),
        session_vectors.num_rows(),
    );
    Ok(())
}

/// The newest batch among `segment`'s rows.
fn newest_batch_of(segment: &[RecordBatch]) -> Result<i64> {
    let mut newest = i64::MIN;
    for rows in segment {
        let batches = i64_values(column(rows, "batch_seq")?.as_ref())?;
        newest = newest.max(batches.into_iter().flatten().max().unwrap_or(i64::MIN));
    }
    Ok(newest)
}

/// `rows`, in batch order, as the segments to ingest: each holds whole batches, so a table that
/// stops after a segment holds every row of each batch it holds, and at most `MAX_BYTES`, in
/// record batches ScanDAL takes.
fn segments(rows: &RecordBatch) -> Result<Vec<Vec<RecordBatch>>> {
    let batches = i64_values(column(rows, "batch_seq")?.as_ref())?;
    let mut segments = Vec::new();
    let (mut start, mut segment_start, mut bytes) = (0, 0, 0);
    let close = |from: usize, to: usize, segments: &mut Vec<Vec<RecordBatch>>| -> Result<()> {
        if to > from {
            segments.push(record_batches(
                &rows.slice(from, to - from),
                RECORD_BATCH_BYTES,
            )?);
        }
        Ok(())
    };
    while start < rows.num_rows() {
        let end = start
            + batches[start..]
                .iter()
                .take_while(|b| **b == batches[start])
                .count();
        let size = batch_bytes(&rows.slice(start, end - start));
        if bytes > 0 && bytes + size > MAX_BYTES {
            close(segment_start, start, &mut segments)?;
            segment_start = start;
            bytes = 0;
        }
        bytes += size;
        start = end;
    }
    close(segment_start, start, &mut segments)?;
    Ok(segments)
}

/// The rollup tables' names, schemas, sort orders and lookup columns, for `setup`.
pub fn tables() -> [(
    &'static str,
    SchemaRef,
    &'static [&'static str],
    Option<&'static str>,
); 2] {
    [
        (ACTIVITY, activity_schema(), &["second", "kind"], None),
        (
            SESSIONS,
            sessions_schema(),
            &["session_id", "batch_seq"],
            Some("session_id"),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use arrow_array::BooleanArray;

    use super::*;

    #[test]
    fn events_are_kinds_of_work() {
        assert_eq!(
            Kind::of(Some("TOOL"), Some("Bash"), Some("tool_use"), false),
            Kind::Tool
        );
        assert_eq!(
            Kind::of(Some("EVENT"), Some("Bash"), Some("tool_result"), false),
            Kind::Result
        );
        assert_eq!(
            Kind::of(Some("EVENT"), Some("Bash"), Some("tool_result"), true),
            Kind::Error
        );
        assert_eq!(
            Kind::of(
                Some("EVENT"),
                Some("user_prompt"),
                Some("user_prompt"),
                false
            ),
            Kind::Prompt
        );
        assert_eq!(
            Kind::of(Some("EVENT"), Some("assistant_thinking"), None, false),
            Kind::Thinking
        );
        assert_eq!(
            Kind::of(Some("EVENT"), Some("assistant_response"), None, false),
            Kind::Reply
        );
        assert_eq!(
            Kind::of(Some("EVENT"), Some("progress"), Some("progress"), false),
            Kind::Other
        );
    }

    #[test]
    fn boilerplate_is_context_and_bare_utility_commands() {
        assert!(is_boilerplate(
            "  <system-reminder>be brief</system-reminder>"
        ));
        assert!(is_boilerplate(
            "<local-command-stdout>ok</local-command-stdout>"
        ));
        assert!(is_boilerplate("# CLAUDE.md\nrules"));
        assert!(is_boilerplate(
            "<command-name>/clear</command-name><command-args></command-args>"
        ));
        assert!(!is_boilerplate("<command-name>/review</command-name>"));
        assert!(!is_boilerplate(
            "<command-name>/model</command-name><command-args>opus</command-args>"
        ));
        assert!(!is_boilerplate("Fix the failing build"));
        assert!(!is_boilerplate("<local-command->x"));
    }

    /// A live row: batch, session, observed time, type, name and event name, prompt, failed.
    type Event<'a> = (i64, &'a str, i64, &'a str, &'a str, Option<&'a str>, bool);

    fn rows(events: &[Event<'_>]) -> RecordBatch {
        let strings = |f: &dyn Fn(&Event<'_>) -> Option<String>| -> ArrayRef {
            Arc::new(events.iter().map(f).collect::<StringArray>())
        };
        let none = |_: &Event<'_>| None::<String>;
        let columns: Vec<(&str, ArrayRef)> = vec![
            (
                "batch_seq",
                Arc::new(Int64Array::from_iter_values(events.iter().map(|e| e.0))),
            ),
            ("session_id", strings(&|e| Some(e.1.to_owned()))),
            ("parent_session_id", strings(&none)),
            ("source_session_id", strings(&none)),
            ("scope_name", strings(&none)),
            ("service_name", strings(&|_| Some("claude-code".to_owned()))),
            ("provided_model_name", strings(&none)),
            ("repo_id", strings(&none)),
            ("user_id", strings(&none)),
            (
                "observed_time",
                Arc::new(TimestampNanosecondArray::from_iter_values(
                    events.iter().map(|e| e.2),
                )),
            ),
            ("type", strings(&|e| Some(e.3.to_owned()))),
            ("name", strings(&|e| Some(e.4.to_owned()))),
            ("event_name", strings(&|e| Some(e.4.to_owned()))),
            (
                "input_tokens",
                Arc::new(Int64Array::from_iter_values(events.iter().map(|_| 1))),
            ),
            (
                "output_tokens",
                Arc::new(Int64Array::from_iter_values(events.iter().map(|_| 2))),
            ),
            ("prompt_text", strings(&|e| e.5.map(str::to_owned))),
            ("ai_title", strings(&none)),
            (
                "failed",
                Arc::new(events.iter().map(|e| Some(e.6)).collect::<BooleanArray>()),
            ),
        ];
        RecordBatch::try_from_iter(columns).unwrap()
    }

    #[test]
    fn rollups_count_each_batch_second_and_session() {
        const S: i64 = 1_000_000_000;
        let rows = rows(&[
            (
                1,
                "a",
                10 * S,
                "EVENT",
                "user_prompt",
                Some("<system-reminder>x"),
                false,
            ),
            (
                1,
                "a",
                10 * S + 1,
                "EVENT",
                "user_prompt",
                Some("Fix the build"),
                false,
            ),
            (1, "a", 11 * S, "TOOL", "Bash", None, false),
            (1, "a", 12 * S, "EVENT", "progress", None, false),
            (1, "b", 12 * S, "EVENT", "tool_result", None, true),
            (2, "a", 21 * S, "EVENT", "assistant_response", None, false),
        ]);
        let attributes = json_object(Some(r#"{"session_success": 70}"#));
        let ended = HashMap::from([("b".to_owned(), (12 * S, attributes))]);
        let rolled = roll(&rows, &ended).unwrap();

        let activity = &rolled.activity;
        assert_eq!(activity.num_rows(), 5);
        let kinds = strings(column(activity, "kind").unwrap().as_ref()).unwrap();
        let events = i64_values(column(activity, "events").unwrap().as_ref()).unwrap();
        assert_eq!((kinds.value(0), events[0]), ("prompt", Some(2)));

        let sessions = &rolled.sessions;
        assert_eq!(sessions.num_rows(), 3);
        let ids = strings(column(sessions, "session_id").unwrap().as_ref()).unwrap();
        let states = strings(column(sessions, "state").unwrap().as_ref()).unwrap();
        let prompts = strings(column(sessions, "prompt").unwrap().as_ref()).unwrap();
        let counts = i64_values(column(sessions, "events").unwrap().as_ref()).unwrap();
        let errors = i64_values(column(sessions, "errors").unwrap().as_ref()).unwrap();
        let success = column(sessions, "success")
            .unwrap()
            .as_primitive::<arrow_array::types::Float64Type>()
            .clone();
        // Rows come by batch, then session. Session a in batch 1: its tool call is its newest
        // state, as progress does not change it, and its prompt is the first that is not context.
        assert_eq!((ids.value(0), counts[0]), ("a", Some(4)));
        assert_eq!(states.value(0), state_value(11 * S, Kind::Tool));
        assert_eq!(untimed(prompts.value(0)), (10 * S + 1, "Fix the build"));
        assert_eq!((ids.value(1), errors[1]), ("b", Some(1)));
        assert_eq!(success.value(1), 70.0);
        assert_eq!(
            (ids.value(2), states.value(2)),
            ("a", state_value(21 * S, Kind::Reply).as_str())
        );
        // Later states sort after earlier ones whatever their kind.
        assert!(state_value(21 * S, Kind::Error) > state_value(11 * S, Kind::Tool));

        let activity = batches_after(&rolled.activity, 1).unwrap();
        let sessions = batches_after(&rolled.sessions, 0).unwrap();
        assert_eq!((activity.num_rows(), sessions.num_rows()), (1, 3));
        assert_eq!(
            newest_batch_of(&segments(&rolled.sessions).unwrap()[0]).unwrap(),
            2
        );
    }
}
