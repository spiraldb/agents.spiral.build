//! Traces: one top-level prompt's turn in a conversation, through the work it started, its
//! subagents' included, as a row of `traces` with the text a search matches and its embedding.
//!
//! The indexer cuts each conversation's rows into traces at its top-level prompts, and writes a
//! trace once it closed, at the earliest of:
//!
//! - its end signal's arrival plus `GRACE`: Claude Code's `interaction` span or Codex's final
//!   `agent_response`;
//! - the next trace's arrival plus `GRACE`;
//! - `QUIET` after a row of it arrived, when none of it arrived since.
//!
//! Arrival is `observed_time`, the table's own clock, so a stalled stream closes nothing early,
//! and `GRACE` waits for the rows an agent exports after the signal. A trace's closing time
//! follows from its rows alone, so a cycle that has seen the table up to arrival `T` writes
//! exactly the traces that closed after the last cycle's `T` and by its own, and a restart
//! resumes from the newest closing time in `traces`. Rows of a trace that arrive after it closed
//! are left out of it. A turn that began more than `LOOKBACK` before it closed is not indexed.
//!
//! A trace of a session the replay plays takes the embedding of the pool trace it copies, which
//! `embed-pool` wrote to `pool_traces` and the indexer reads when it starts; one that copies no
//! pool trace is left out. Only other traces are embedded.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use arrow_array::cast::AsArray;
use arrow_array::{
    Array, ArrayRef, BooleanArray, Int64Array, RecordBatch, StringArray, TimestampNanosecondArray,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use spiral::emit::{Aggregate, Emit};
use spiral::expr::{self, Expr};
use spiral::{Client, Commit, PublishError, ScanOptions, Table};
use tokio::sync::watch;

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::config::Config;
use crate::db::Store;
use crate::embedder::{Embedder, embedding_column, embedding_type};
use crate::events::{INTERACTION, PROMPT, TOOL_RESULT};
use crate::log;
use crate::platform::{LIVE, embedded_installation_client, has_table, main_head};
use crate::pool_traces::{Embedding, POOL_TRACES, PoolVectors};
use crate::reads::{expression, named, timestamp_literal};
use crate::selection::{any_of, max, min};

/// The table of closed traces, and the Vector Index over their embeddings.
pub const TRACES: &str = "traces";
pub const TRACE_VECTOR_INDEX: &str = "trace_vector_index";

const NS_PER_S: i64 = 1_000_000_000;
/// How long after a trace's end signal, or the next trace's start, its last rows may still come.
const GRACE_NS: i64 = 60 * NS_PER_S;
/// How long a trace with no new rows takes to close.
const QUIET_NS: i64 = 600 * NS_PER_S;
/// How far back a conversation's read reaches for the start of a closing trace.
const LOOKBACK_NS: i64 = 3 * 3_600 * NS_PER_S;
/// How often the indexer looks for closed traces.
const EVERY: Duration = Duration::from_secs(60);
/// How long the indexer waits after a failed cycle.
const RETRY: Duration = Duration::from_secs(30);
/// Conversations one read of `events` covers.
const CONVERSATIONS_PER_READ: usize = 100;
/// The most conversations one cycle looks at; more wait for the next.
const MAX_DUE: u32 = 100_000;
/// Codex's reply event, which it exports only for a turn's final answer.
const CODEX_FINAL_ANSWER: &str = "codex.agent_response";
/// Characters of a trace's prompt and reply that `traces` keeps for display.
const SHOWN_CHARS: usize = 2_000;
/// Characters of a trace's prompts, and of its reply, that its document holds. The model reads
/// about 2,000 tokens of a document and drops the rest, so these come first and the lists after
/// them are capped.
const DOCUMENT_TEXT_CHARS: usize = 2_400;
/// The most tools, commands and files a document lists, and the characters it keeps of a command.
const DOCUMENT_LIST_ITEMS: usize = 20;
const DOCUMENT_COMMAND_CHARS: usize = 120;

/// The `events` columns a trace is cut and described from.
const ROW_COLUMNS: [&str; 21] = [
    "observed_time",
    "event_time",
    "root_session_id",
    "session_id",
    "sequence",
    "parent_session_id",
    "prompt_id",
    "kind",
    "event_name",
    "agent",
    "user_id",
    "repo",
    "model",
    "prompt_text",
    "response_text",
    "tool_name",
    "tool_failed",
    "command",
    "file_path",
    "mcp_tool",
    "source_session_id",
];

/// The columns of `traces`, in order.
pub fn schema() -> SchemaRef {
    let time = DataType::Timestamp(TimeUnit::Nanosecond, None);
    let text = |name: &str| Field::new(name, DataType::Utf8, true);
    Arc::new(Schema::new(vec![
        Field::new("trace_id", DataType::Utf8, false),
        Field::new("root_session_id", DataType::Utf8, false),
        text("agent"),
        text("user_id"),
        text("repo"),
        text("model"),
        Field::new("started_at", time.clone(), false),
        Field::new("ended_at", time.clone(), false),
        Field::new("closed_at", time, false),
        text("prompt"),
        text("response"),
        Field::new("document", DataType::Utf8, false),
        Field::new("tool_calls", DataType::Int64, false),
        Field::new("tool_failures", DataType::Int64, false),
        text("source_session_id"),
        Field::new("embedding", embedding_type(), false),
    ]))
}

/// An `events` row as a trace reads it.
#[derive(Clone, Debug, Default)]
pub struct Row {
    /// When the row arrived.
    pub observed_ns: i64,
    /// When it happened: the agent's own time, else its arrival.
    pub happened_ns: i64,
    pub root_session_id: String,
    pub session_id: String,
    /// Claude Code's number for the record among its process's.
    pub sequence: Option<i64>,
    /// Whether the row is the top-level session's own, not a subagent's.
    pub is_top_level: bool,
    pub prompt_id: Option<String>,
    pub kind: String,
    pub event_name: Option<String>,
    pub agent: Option<String>,
    pub user_id: Option<String>,
    pub repo: Option<String>,
    pub model: Option<String>,
    pub prompt_text: Option<String>,
    pub response_text: Option<String>,
    pub tool_name: Option<String>,
    pub tool_failed: bool,
    pub command: Option<String>,
    pub file_path: Option<String>,
    pub mcp_tool: Option<String>,
    pub source_session_id: Option<String>,
}

impl Row {
    fn starts_trace(&self) -> bool {
        self.is_top_level && self.kind == PROMPT
    }

    fn ends_trace(&self) -> bool {
        self.is_top_level
            && (self.kind == INTERACTION || self.event_name.as_deref() == Some(CODEX_FINAL_ANSWER))
    }

    /// Whether `prompt` continues this row's turn: Claude Code keeps a turn's prompt ID for the
    /// prompts a user queues while it runs.
    fn same_turn(&self, prompt: &Row) -> bool {
        self.prompt_id.is_some() && self.prompt_id == prompt.prompt_id
    }
}

/// A closed trace: its rows in the order they happened, its prompt first, up to its closing.
#[derive(Debug)]
pub struct Trace<'a> {
    pub id: String,
    pub rows: Vec<&'a Row>,
    pub closed_ns: i64,
}

impl Trace<'_> {
    pub fn prompt(&self) -> &Row {
        self.rows[0]
    }

    /// The turn's prompts: the one that started it and those queued while it ran.
    pub fn prompts(&self) -> String {
        distinct(&self.rows, |row| {
            row.starts_trace()
                .then_some(row.prompt_text.as_deref())
                .flatten()
        })
        .join("\n\n")
    }

    /// The top-level session's last reply: the turn's answer.
    fn reply(&self) -> Option<&str> {
        self.rows
            .iter()
            .rev()
            .find(|row| row.is_top_level && row.response_text.is_some())
            .and_then(|row| row.response_text.as_deref())
    }
}

/// The traces of one conversation's `rows` that had closed by `now_ns`, its newest arrival.
/// Rows before its first prompt in `rows` belong to a turn that began before them, which is left
/// out.
pub fn closed_traces(rows: &[Row], now_ns: i64) -> Vec<Trace<'_>> {
    let mut ordered: Vec<&Row> = rows.iter().collect();
    ordered.sort_by_key(|row| (row.happened_ns, row.observed_ns));
    // An exporter that resends a batch it timed out on stores its records again, so a trace
    // keeps each record's first arrival. Claude Code numbers its records; other agents' are told
    // apart by what they hold.
    let mut seen = HashSet::new();
    ordered.retain(|row| {
        seen.insert((
            &row.session_id,
            row.happened_ns,
            row.sequence,
            &row.kind,
            &row.event_name,
            &row.prompt_id,
            &row.tool_name,
            &row.command,
            &row.file_path,
        ))
    });
    let mut turns: Vec<Vec<&Row>> = Vec::new();
    for row in ordered {
        match turns.last_mut() {
            Some(turn) if !row.starts_trace() || turn[0].same_turn(row) => turn.push(row),
            _ if row.starts_trace() => turns.push(vec![row]),
            _ => {}
        }
    }
    let next_arrivals: Vec<Option<i64>> = turns
        .iter()
        .skip(1)
        .map(|turn| Some(turn[0].observed_ns))
        .chain([None])
        .collect();
    turns
        .into_iter()
        .zip(next_arrivals)
        .filter_map(|(rows, next_arrival)| {
            let closed_ns = closing_time(&rows, next_arrival, now_ns)?;
            let rows: Vec<&Row> = rows
                .into_iter()
                .enumerate()
                .filter(|(i, row)| *i == 0 || row.observed_ns <= closed_ns)
                .map(|(_, row)| row)
                .collect();
            let prompt = rows[0];
            let id = prompt
                .prompt_id
                .clone()
                .unwrap_or_else(|| format!("{}@{}", prompt.session_id, prompt.happened_ns));
            Some(Trace {
                id,
                rows,
                closed_ns,
            })
        })
        .collect()
}

/// When a turn of `rows`, the next of which arrived at `next_arrival`, closed, if by `now_ns`.
fn closing_time(rows: &[&Row], next_arrival: Option<i64>, now_ns: i64) -> Option<i64> {
    let mut arrivals: Vec<i64> = rows.iter().map(|row| row.observed_ns).collect();
    arrivals.sort_unstable();
    let last = *arrivals.last()?;
    let quiet = arrivals
        .windows(2)
        .find(|pair| pair[1] - pair[0] >= QUIET_NS)
        .map_or(last, |pair| pair[0])
        + QUIET_NS;
    let ended = rows
        .iter()
        .filter(|row| row.ends_trace())
        .map(|row| row.observed_ns + GRACE_NS)
        .min();
    let followed = next_arrival.map(|arrival| arrival + GRACE_NS);
    [Some(quiet), ended, followed]
        .into_iter()
        .flatten()
        .min()
        .filter(|&closed| closed <= now_ns)
}

/// The text a trace is searched by, lexically and by its embedding: what was asked and answered,
/// then the tools it used, the commands it ran and the files it named. It holds nothing of the
/// session's identity or time, so a replayed trace reads the same on every pass.
pub fn document(trace: &Trace<'_>) -> String {
    let rows = &trace.rows;
    let tools = distinct(rows, |row| {
        row.mcp_tool.as_deref().or(row.tool_name.as_deref())
    });
    let commands = distinct(rows, |row| {
        row.command
            .as_deref()
            .map(|command| clipped(command, DOCUMENT_COMMAND_CHARS))
    });
    let files = distinct(rows, |row| row.file_path.as_deref());
    let mut parts = vec![clipped(&trace.prompts(), DOCUMENT_TEXT_CHARS).to_owned()];
    if let Some(reply) = trace.reply() {
        parts.push(format!("Answer: {}", clipped(reply, DOCUMENT_TEXT_CHARS)));
    }
    for (label, values, separator) in [
        ("Tools", tools, ", "),
        ("Commands", commands, "; "),
        ("Files", files, ", "),
    ] {
        if !values.is_empty() {
            let listed = &values[..values.len().min(DOCUMENT_LIST_ITEMS)];
            parts.push(format!("{label}: {}", listed.join(separator)));
        }
    }
    parts.retain(|part| !part.trim().is_empty());
    parts.join("\n\n")
}

/// The distinct values `field` takes over `rows`, in the order they first appear.
fn distinct<'a>(rows: &[&'a Row], field: impl Fn(&'a Row) -> Option<&'a str>) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    rows.iter()
        .filter_map(|&row| field(row))
        .filter(|value| seen.insert(*value))
        .collect()
}

/// `text` cut to `chars` characters.
fn clipped(text: &str, chars: usize) -> &str {
    text.char_indices()
        .nth(chars)
        .map_or(text, |(cut, _)| &text[..cut])
}

/// Run the indexer for the demo Project while the process runs, holding its lease so that one
/// backend writes its traces.
pub async fn run(config: Arc<Config>, store: Store, mut stopping: watch::Receiver<bool>) {
    let project = config.platform.project.clone();
    while !*stopping.borrow() {
        let served: Result<()> = async {
            let Some(_lease) = store.lease("indexer", &project, &mut stopping).await? else {
                return Ok(());
            };
            log!("indexer: holding the lease for {project}");
            let client = embedded_installation_client(&config.platform).await?;
            let pool = PoolVectors::read(&main_head(&client, &project).await?).await?;
            log!("indexer: read {} embeddings of {POOL_TRACES}", pool.len());
            if pool.len() == 0 {
                log!("indexer: played traces are left out until embed-pool fills {POOL_TRACES}");
            }
            let mut indexer = Indexer {
                client,
                project: project.clone(),
                embedder: Embedder::from_env()?,
                pool,
                indexed_through: None,
            };
            loop {
                let Written {
                    traces,
                    pooled,
                    left_out,
                } = indexer.cycle().await?;
                if traces + left_out > 0 {
                    log!(
                        "indexer: wrote {traces} traces, {pooled} with their pool trace's embedding; \
                         left out {left_out} played traces that copy no pool trace"
                    );
                }
                if wait(&mut stopping, EVERY).await {
                    return Ok(());
                }
            }
        }
        .await;
        if let Err(error) = served {
            let message: String = format!("{error:#}").chars().take(300).collect();
            log!("indexer: {message}; retrying in {} s", RETRY.as_secs());
            wait(&mut stopping, RETRY).await;
        }
    }
}

/// Waits `duration` unless the process is stopping; returns whether it is.
async fn wait(stopping: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    if *stopping.borrow() {
        return true;
    }
    let _ = tokio::time::timeout(duration, stopping.changed()).await;
    *stopping.borrow()
}

struct Indexer {
    client: Client,
    project: String,
    embedder: Embedder,
    pool: PoolVectors,
    /// The arrival up to which every closed trace is in `traces`.
    indexed_through: Option<i64>,
}

/// The traces a cycle wrote, how many of them copy a pool trace's embedding, and how many played
/// traces it left out for copying none.
#[derive(Default)]
struct Written {
    traces: usize,
    pooled: usize,
    left_out: usize,
}

impl Written {
    fn add(&mut self, other: Self) {
        self.traces += other.traces;
        self.pooled += other.pooled;
        self.left_out += other.left_out;
    }
}

impl Indexer {
    /// Write the traces that closed since the last cycle.
    async fn cycle(&mut self) -> Result<Written> {
        let head = main_head(&self.client, &self.project).await?;
        if !has_table(&head, TRACES).await? {
            return Err(anyhow!("{TRACES} is missing; run setup"));
        }
        let (events, traces) = tokio::try_join!(head.table(LIVE), head.table(TRACES))?;
        let since = match self.indexed_through {
            Some(since) => since,
            None => newest_closing(&traces).await?.unwrap_or_else(|| {
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) - LOOKBACK_NS
            }),
        };
        let Some(Due { now, conversations }) = due(&events, since).await? else {
            return Ok(Written::default());
        };
        let mut rows = Vec::new();
        let mut written = Written::default();
        for ids in conversations.chunks(CONVERSATIONS_PER_READ) {
            let read = conversation_rows(&events, ids, now).await?;
            // A trace whose agent kept its prompt back, and that answered and called nothing, has
            // nothing to search by.
            let closing: Vec<(Trace<'_>, String)> = read
                .values()
                .flat_map(|conversation| closed_traces(conversation, now))
                .filter(|trace| trace.closed_ns > since)
                .map(|trace| {
                    let document = document(&trace);
                    (trace, document)
                })
                .filter(|(_, document)| !document.is_empty())
                .collect();
            if !closing.is_empty() {
                let (batch, of_batch) = self.trace_rows(closing).await?;
                rows.push(batch);
                written.add(of_batch);
            }
        }
        if written.traces > 0 {
            let appended = traces.append((schema(), rows)).await?;
            let mut commit = head
                .commit()
                .message(format!("Index {} traces", written.traces));
            commit.update_table(&appended)?;
            publish(commit).await?;
        }
        self.indexed_through = Some(now);
        Ok(written)
    }

    /// `traces` and their documents as rows of `traces`, embedded, but the played traces that copy
    /// no pool trace; and what it wrote and left out.
    async fn trace_rows(&self, traces: Vec<(Trace<'_>, String)>) -> Result<(RecordBatch, Written)> {
        let mut written = Written::default();
        let mut kept = Vec::new();
        let mut documents = Vec::new();
        let mut vectors: Vec<Option<Vec<f32>>> = Vec::new();
        let mut to_embed = Vec::new();
        for (trace, document) in traces {
            match self.pool.embedding(&trace, &document) {
                Embedding::Pool(vector) => {
                    written.pooled += 1;
                    vectors.push(Some(vector.to_vec()));
                }
                Embedding::Embed => {
                    to_embed.push(document.clone());
                    vectors.push(None);
                }
                Embedding::Missing => {
                    written.left_out += 1;
                    continue;
                }
            }
            kept.push(trace);
            documents.push(document);
        }
        let mut embedded = self.embedder.embed_documents(&to_embed).await?.into_iter();
        let vectors = vectors
            .into_iter()
            .map(|vector| vector.or_else(|| embedded.next()))
            .collect::<Option<Vec<_>>>()
            .context("Vertex AI returned fewer embeddings than documents")?;
        written.traces = kept.len();
        Ok((trace_batch(&kept, documents, &vectors)?, written))
    }
}

/// `traces` with their `documents` and `vectors` as a batch of `traces`.
fn trace_batch(
    traces: &[Trace<'_>],
    documents: Vec<String>,
    vectors: &[Vec<f32>],
) -> Result<RecordBatch> {
    let text = |value: fn(&Trace<'_>) -> Option<String>| -> ArrayRef {
        Arc::new(StringArray::from(
            traces.iter().map(value).collect::<Vec<_>>(),
        ))
    };
    let time = |value: fn(&Trace<'_>) -> i64| -> ArrayRef {
        Arc::new(TimestampNanosecondArray::from(
            traces.iter().map(value).collect::<Vec<_>>(),
        ))
    };
    let count = |counted: fn(&Row) -> bool| -> ArrayRef {
        Arc::new(Int64Array::from(
            traces
                .iter()
                .map(|trace| trace.rows.iter().filter(|&&row| counted(row)).count() as i64)
                .collect::<Vec<_>>(),
        ))
    };
    let columns: Vec<ArrayRef> = vec![
        text(|trace| Some(trace.id.clone())),
        text(|trace| Some(trace.prompt().root_session_id.clone())),
        text(|trace| trace.prompt().agent.clone()),
        text(|trace| trace.prompt().user_id.clone()),
        text(|trace| trace.prompt().repo.clone()),
        text(|trace| trace.rows.iter().rev().find_map(|row| row.model.clone())),
        time(|trace| trace.prompt().happened_ns),
        time(|trace| {
            trace
                .rows
                .iter()
                .map(|row| row.happened_ns)
                .max()
                .unwrap_or(0)
        }),
        time(|trace| trace.closed_ns),
        text(|trace| Some(clipped(&trace.prompts(), SHOWN_CHARS).to_owned())),
        text(|trace| Some(clipped(trace.reply()?, SHOWN_CHARS).to_owned())),
        Arc::new(StringArray::from(documents)),
        count(|row| row.kind == TOOL_RESULT),
        count(|row| row.kind == TOOL_RESULT && row.tool_failed),
        text(|trace| trace.prompt().source_session_id.clone()),
        embedding_column(vectors),
    ];
    Ok(RecordBatch::try_new(schema(), columns)?)
}

/// The conversations that may hold a trace that closed after `since`, and the newest arrival in
/// `events`.
struct Due {
    now: i64,
    conversations: Vec<String>,
}

/// The conversations that may have closed a trace after `since`: those where a trace started or
/// ended in time to close since, or whose newest row arrived `QUIET` before then. None when
/// nothing arrived.
async fn due(events: &Table, since: i64) -> Result<Option<Due>> {
    let marks_from = since - GRACE_NS;
    let mark = expr::and(
        expr::is_null(expr::col("parent_session_id")),
        expr::or(
            expr::or(
                expr::eq(expr::col("kind"), expr::lit(PROMPT)),
                expr::eq(expr::col("kind"), expr::lit(INTERACTION)),
            ),
            expr::eq(expr::col("event_name"), expr::lit(CODEX_FINAL_ANSWER)),
        ),
    );
    let recent_mark = expr::case_when(
        vec![(
            expr::and(
                mark,
                expr::gt(expr::col("observed_time"), timestamp_literal(marks_from)?),
            ),
            expr::col("observed_time"),
        )],
        None,
    )
    .expect("one branch");
    let scan = events
        .scan(ScanOptions {
            projection: Some(vec![
                named("root_session_id", expr::col("root_session_id"))?,
                named("observed_time", expr::col("observed_time"))?,
                named("mark_time", recent_mark)?,
            ]),
            filter: Some(expression(arrived_after(since - QUIET_NS)?)?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates: vec![
                    max("last_seen", "observed_time"),
                    min("first_mark", "mark_time"),
                ],
                groups: vec!["root_session_id".to_owned()],
                max_groups: Some(MAX_DUE),
                order_by: None,
                limit: None,
            })),
            ..ScanOptions::default()
        })
        .await?;
    let groups = read_all(scan).await?;
    let ids = strings(column(&groups, "root_session_id")?.as_ref())?;
    let last_seen = i64_values(column(&groups, "last_seen")?.as_ref())?;
    let first_mark = i64_values(column(&groups, "first_mark")?.as_ref())?;
    let Some(now) = last_seen.iter().flatten().copied().max() else {
        return Ok(None);
    };
    let conversations = (0..groups.num_rows())
        .filter(|&i| ids.is_valid(i))
        .filter(|&i| {
            let went_quiet =
                last_seen[i].is_some_and(|last| last > since - QUIET_NS && last <= now - QUIET_NS);
            let marked = first_mark[i].is_some_and(|mark| mark <= now - GRACE_NS);
            went_quiet || marked
        })
        .map(|i| ids.value(i).to_owned())
        .collect();
    Ok(Some(Due { now, conversations }))
}

/// The rows of conversations `ids` that arrived within `LOOKBACK_NS` before `now`, by
/// conversation.
async fn conversation_rows(
    events: &Table,
    ids: &[String],
    now: i64,
) -> Result<BTreeMap<String, Vec<Row>>> {
    let in_ids = any_of("root_session_id", ids).context("no conversations")?;
    let window = expr::and(
        arrived_after(now - LOOKBACK_NS)?,
        expr::lt_eq(expr::col("observed_time"), timestamp_literal(now)?),
    );
    let scan = events
        .scan(ScanOptions {
            columns: Some(ROW_COLUMNS.map(str::to_owned).to_vec()),
            filter: Some(expression(expr::and(in_ids, window))?),
            ..ScanOptions::default()
        })
        .await?;
    let batch = read_all(scan).await?;
    let mut by_conversation: BTreeMap<String, Vec<Row>> = BTreeMap::new();
    for row in rows_of(&batch)? {
        by_conversation
            .entry(row.root_session_id.clone())
            .or_default()
            .push(row);
    }
    Ok(by_conversation)
}

fn arrived_after(nanos: i64) -> Result<Expr> {
    Ok(expr::gt(
        expr::col("observed_time"),
        timestamp_literal(nanos)?,
    ))
}

/// `batch`'s rows of `ROW_COLUMNS`, without those of no conversation.
pub fn rows_of(batch: &RecordBatch) -> Result<Vec<Row>> {
    let text = |name: &str| -> Result<StringArray> { strings(column(batch, name)?.as_ref()) };
    let observed = i64_values(column(batch, "observed_time")?.as_ref())?;
    let happened = i64_values(column(batch, "event_time")?.as_ref())?;
    let sequence = i64_values(column(batch, "sequence")?.as_ref())?;
    let root = text("root_session_id")?;
    let session = text("session_id")?;
    let parent = text("parent_session_id")?;
    let failed: &BooleanArray = column(batch, "tool_failed")?.as_boolean();
    let texts: Vec<StringArray> = [
        "prompt_id",
        "kind",
        "event_name",
        "agent",
        "user_id",
        "repo",
        "model",
        "prompt_text",
        "response_text",
        "tool_name",
        "command",
        "file_path",
        "mcp_tool",
        "source_session_id",
    ]
    .iter()
    .map(|name| text(name))
    .collect::<Result<_>>()?;
    let value =
        |array: &StringArray, i: usize| array.is_valid(i).then(|| array.value(i).to_owned());
    let mut rows = Vec::with_capacity(batch.num_rows());
    for i in 0..batch.num_rows() {
        let (Some(observed_ns), true) = (observed[i], root.is_valid(i)) else {
            continue;
        };
        let [
            prompt_id,
            kind,
            event_name,
            agent,
            user_id,
            repo,
            model,
            prompt_text,
            response_text,
            tool_name,
            command,
            file_path,
            mcp_tool,
            source_session_id,
        ] = std::array::from_fn(|index| value(&texts[index], i));
        rows.push(Row {
            observed_ns,
            happened_ns: happened[i].unwrap_or(observed_ns),
            root_session_id: root.value(i).to_owned(),
            session_id: value(&session, i).unwrap_or_default(),
            sequence: sequence[i],
            is_top_level: !parent.is_valid(i),
            prompt_id,
            kind: kind.unwrap_or_default(),
            event_name,
            agent,
            user_id,
            repo,
            model,
            prompt_text,
            response_text,
            tool_name,
            tool_failed: failed.is_valid(i) && failed.value(i),
            command,
            file_path,
            mcp_tool,
            source_session_id,
        });
    }
    Ok(rows)
}

/// The newest closing time in `traces`, from which a restart resumes.
async fn newest_closing(traces: &Table) -> Result<Option<i64>> {
    let scan = traces
        .scan(ScanOptions {
            columns: Some(vec!["closed_at".to_owned()]),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates: vec![max("closed_at", "closed_at")],
                groups: Vec::new(),
                max_groups: None,
                order_by: None,
                limit: None,
            })),
            ..ScanOptions::default()
        })
        .await?;
    let groups = read_all(scan).await?;
    Ok(i64_values(column(&groups, "closed_at")?.as_ref())?
        .into_iter()
        .flatten()
        .max())
}

/// Publish `commit`, sending it again while its outcome is unknown.
async fn publish(commit: Commit) -> Result<()> {
    let mut sent = commit.publish().await;
    for _ in 0..3 {
        sent = match sent {
            Err(PublishError::Unknown { commit, message }) => {
                log!("indexer: publishing is sent again: {message}");
                commit.publish().await
            }
            done => done,
        };
    }
    sent.map(drop).map_err(|error| anyhow!(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60 * NS_PER_S;

    fn row(at_min: i64, kind: &str) -> Row {
        Row {
            observed_ns: at_min * MIN,
            happened_ns: at_min * MIN,
            root_session_id: "s".to_owned(),
            session_id: "s".to_owned(),
            is_top_level: true,
            kind: kind.to_owned(),
            ..Row::default()
        }
    }

    fn prompt(at_min: i64, id: &str) -> Row {
        Row {
            prompt_id: Some(id.to_owned()),
            ..row(at_min, PROMPT)
        }
    }

    fn closed(rows: &[Row], now_min: i64) -> Vec<(String, i64)> {
        closed_traces(rows, now_min * MIN)
            .into_iter()
            .map(|trace| (trace.id, trace.closed_ns / MIN))
            .collect()
    }

    #[test]
    fn a_trace_closes_after_its_end_the_next_trace_or_quiet() {
        let rows = [
            prompt(0, "a"),
            row(2, TOOL_RESULT),
            row(3, INTERACTION),
            prompt(20, "b"),
            row(21, TOOL_RESULT),
            prompt(25, "c"),
            row(26, TOOL_RESULT),
        ];
        assert_eq!(closed(&rows, 3), []);
        assert_eq!(closed(&rows, 4), [("a".to_owned(), 4)]);
        assert_eq!(
            closed(&rows, 36),
            [
                ("a".to_owned(), 4),
                ("b".to_owned(), 26),
                ("c".to_owned(), 36)
            ]
        );
    }

    #[test]
    fn a_queued_prompt_continues_its_turn_and_rows_before_the_first_prompt_are_dropped() {
        let rows = [
            row(0, TOOL_RESULT),
            prompt(1, "a"),
            prompt(2, "a"),
            row(3, TOOL_RESULT),
        ];
        let traces = closed_traces(&rows, 20 * MIN);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].rows.len(), 3);
        assert_eq!(traces[0].closed_ns, 13 * MIN);
    }

    #[test]
    fn rows_after_a_quiet_close_stay_out_of_the_trace() {
        let rows = [prompt(0, "a"), row(1, TOOL_RESULT), row(15, TOOL_RESULT)];
        let traces = closed_traces(&rows, 30 * MIN);
        assert_eq!(traces[0].closed_ns, 11 * MIN);
        assert_eq!(traces[0].rows.len(), 2);
    }

    #[test]
    fn a_document_holds_the_ask_the_answer_and_each_tool_command_and_file_once() {
        let mut ask = prompt(0, "a");
        ask.prompt_text = Some("fix the flaky test".to_owned());
        let shell = Row {
            tool_name: Some("Bash".to_owned()),
            command: Some("cargo test".to_owned()),
            ..row(1, TOOL_RESULT)
        };
        let read = Row {
            tool_name: Some("Read".to_owned()),
            file_path: Some("src/a.rs".to_owned()),
            ..row(2, TOOL_RESULT)
        };
        let mut answer = row(3, "response");
        answer.response_text = Some("It passes now.".to_owned());
        let rows = [ask, shell.clone(), read, shell, answer];
        let traces = closed_traces(&rows, 20 * MIN);
        assert_eq!(
            document(&traces[0]),
            "fix the flaky test\n\nAnswer: It passes now.\n\nTools: Bash, Read\n\n\
             Commands: cargo test\n\nFiles: src/a.rs"
        );
    }

    #[test]
    fn a_resent_record_joins_the_trace_once_even_when_prompts_share_a_time() {
        let first = prompt(0, "a");
        let second = Row {
            observed_ns: first.observed_ns + 1,
            ..prompt(0, "b")
        };
        let call = Row {
            tool_name: Some("Bash".to_owned()),
            ..row(1, TOOL_RESULT)
        };
        let resent = |row: &Row| Row {
            observed_ns: row.observed_ns + 5 * NS_PER_S,
            ..row.clone()
        };
        let rows = [
            first.clone(),
            second.clone(),
            call.clone(),
            resent(&first),
            resent(&second),
            resent(&call),
        ];
        let traces = closed_traces(&rows, 20 * MIN);
        let ids: Vec<&str> = traces.iter().map(|trace| trace.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(traces[1].rows.len(), 2);
    }

    #[test]
    fn a_subagent_reply_does_not_end_the_trace() {
        let mut reply = row(2, "response");
        reply.event_name = Some(CODEX_FINAL_ANSWER.to_owned());
        reply.is_top_level = false;
        let rows = [prompt(0, "a"), reply];
        assert_eq!(closed(&rows, 5), []);
    }
}
