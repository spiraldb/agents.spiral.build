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
//! The indexer uses `observed_time` until it reaches the last event.
//! After a pause, it allows `REREAD_NS` for late writes before it closes the last turns.
//!
//! Rows are taken in the order they arrived, and each joins the trace whose prompt happened last
//! before it. An open trace keeps what its row and document need rather than its rows, so the
//! indexer holds every open conversation for as long as it holds its lease, and each cycle reads
//! only the rows that arrived since the last one. It starts by reading `LOOKBACK` back, for the
//! traces open then, and writes those that close after the newest closing time in `traces`; a
//! trace that began before that is not indexed. `embed-pool` cuts the replay pool's sessions the
//! same way, so that a played copy's document is its pool trace's.
//!
//! A trace of a session the replay plays takes the embedding of the pool trace it copies, which
//! `embed-pool` wrote to `pool_traces` and the indexer reads when it starts; one that copies no
//! pool trace is left out. Only other traces are embedded.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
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
use spiral::{BranchHead, Client, Commit, PublishError, ScanOptions, Table};
use tokio::sync::watch;

use crate::arrow_util::{column, i64_values, read_all, read_batches, strings};
use crate::config::Config;
use crate::db::Store;
use crate::embedder::{Embedder, embedding_column, embedding_type};
use crate::events::{INTERACTION, PROMPT, TOOL_RESULT};
use crate::log;
use crate::platform::{LIVE, embedded_installation_client, has_table, main_head};
use crate::pool_traces::{Embedding, POOL_TRACES, PoolVectors};
use crate::reads::{expression, timestamp_literal};
use crate::selection::max;

/// The table of closed traces, and the Vector Index over their embeddings.
pub const TRACES: &str = "traces";
pub const TRACE_VECTOR_INDEX: &str = "trace_vector_index";

const NS_PER_S: i64 = 1_000_000_000;
/// How long after a trace's end signal, or the next trace's start, its last rows may still come.
const GRACE_NS: i64 = 60 * NS_PER_S;
/// How long a trace with no new rows takes to close.
const QUIET_NS: i64 = 600 * NS_PER_S;
/// How far back the indexer reads when it starts, for the traces open then.
const LOOKBACK_NS: i64 = 3 * 3_600 * NS_PER_S;
/// The most arrivals one read covers, so that the indexer holds about a minute of rows at a time.
const MOST_READ_NS: i64 = 60 * NS_PER_S;
/// How long after it arrived a row may still be stored: a read covers that much again.
const REREAD_NS: i64 = 120 * NS_PER_S;
/// How long a row that arrived before any trace it could join is kept: its prompt may be stored
/// after it.
const HOLD_NS: i64 = GRACE_NS;
/// How long a conversation remembers a trace it closed, so that the trace's prompt, read or sent
/// again, does not open it again.
const CLOSED_KEPT_NS: i64 = QUIET_NS;
/// How often the indexer looks for closed traces.
const EVERY: Duration = Duration::from_secs(60);
/// How long the indexer waits after a failed cycle.
const RETRY: Duration = Duration::from_secs(30);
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

    fn order(&self) -> Order {
        (self.happened_ns, self.observed_ns)
    }
}

/// When a row happened, then when it arrived: the order a conversation's traces are cut in.
type Order = (i64, i64);

/// A closed trace: what `traces` stores of it.
#[derive(Debug)]
pub struct Trace {
    pub id: String,
    pub root_session_id: String,
    pub agent: Option<String>,
    pub user_id: Option<String>,
    pub repo: Option<String>,
    pub source_session_id: Option<String>,
    /// The model its newest row that names one names.
    pub model: Option<String>,
    /// When its prompt happened, when its newest row happened, and when it closed.
    pub started_ns: i64,
    pub ended_ns: i64,
    pub closed_ns: i64,
    /// The turn's prompts: the one that started it and those queued while it ran.
    pub prompts: String,
    /// The top-level session's last reply, the turn's answer, cut to `DOCUMENT_TEXT_CHARS`.
    pub reply: Option<String>,
    /// The tools it used, the commands it ran and the files it named, as many as its document
    /// lists, in the order they first happened.
    pub tools: Vec<String>,
    pub commands: Vec<String>,
    pub files: Vec<String>,
    pub tool_calls: i64,
    pub tool_failures: i64,
}

/// The traces of one conversation's `rows` that had closed by `now_ns`, in the order they began,
/// from the rows that had arrived by then. Rows that happened before the first prompt belong to a
/// turn that began before them, which is left out.
pub fn closed_traces(rows: &[Row], now_ns: i64) -> Vec<Trace> {
    let mut arrived: Vec<&Row> = rows
        .iter()
        .filter(|row| row.observed_ns <= now_ns)
        .collect();
    arrived.sort_by_key(|row| (row.observed_ns, row.happened_ns));
    let mut conversation = Conversation::default();
    let mut closed = Vec::new();
    for row in arrived {
        conversation.take(row, &mut closed);
    }
    conversation.close_by(now_ns, &mut closed);
    closed.sort_by_key(|trace| trace.started_ns);
    closed
}

/// One conversation as it is cut: its traces still open, in the order they began; the rows that
/// arrived before any trace they could join, kept `HOLD` in case their prompt is stored after
/// them; and the traces it closed within `CLOSED_KEPT`, whose prompts and rows, read or sent
/// again, open or join no other.
#[derive(Default)]
struct Conversation {
    open: Vec<OpenTrace>,
    waiting: Vec<Row>,
    closed: Vec<Closed>,
}

/// A trace a conversation closed: its ID, where it began, and when it closed.
struct Closed {
    id: String,
    start: Order,
    closed_ns: i64,
}

impl Conversation {
    /// Take `row`, after closing the traces that closed before it arrived; the traces it closes go
    /// to `closed`. Rows come in the order they arrived, but for those a read covers again.
    fn take(&mut self, row: &Row, closed: &mut Vec<Trace>) {
        self.close_by(row.observed_ns - 1, closed);
        let at = row.order();
        // A row joins the trace whose prompt happened last before it.
        let joins = self.open.iter().rposition(|trace| trace.start <= at);
        if !row.starts_trace() {
            match joins {
                Some(i) => self.open[i].take(row),
                // It happened before every open trace began: in one that closed, or was never read.
                None if !self.open.is_empty() => {}
                // It arrived by the close of a trace that began before it, so it was that trace's.
                None if self
                    .closed
                    .iter()
                    .any(|closed| closed.start <= at && row.observed_ns <= closed.closed_ns) => {}
                None => self.waiting.push(row.clone()),
            }
            return;
        }
        let id = trace_id(row);
        // A prompt queued while its turn ran, or one sent again, joins its trace.
        let continued = self
            .open
            .iter()
            .position(|trace| trace.id == id)
            .or(joins.filter(|&i| self.open[i].is_continued_by(row)));
        if let Some(i) = continued {
            self.open[i].take(row);
        } else if !self.closed.iter().any(|closed| closed.id == id) {
            self.open_trace(row, joins.map_or(0, |i| i + 1));
        }
    }

    /// Open the trace `prompt` begins, at `at` among the open ones, with the waiting rows that
    /// happened after it; the others can join no trace.
    fn open_trace(&mut self, prompt: &Row, at: usize) {
        let mut trace = OpenTrace::new(prompt);
        trace.next_prompt_ns = self.open.get(at).map(|next| next.start.1);
        if let Some(previous) = at.checked_sub(1).map(|i| &mut self.open[i]) {
            previous.next_prompt_ns = Some(prompt.observed_ns);
        }
        for row in std::mem::take(&mut self.waiting) {
            if row.order() >= trace.start {
                trace.take(&row);
            }
        }
        self.open.insert(at, trace);
    }

    /// Close the traces that closed by `through_ns`, into `closed`.
    fn close_by(&mut self, through_ns: i64, closed: &mut Vec<Trace>) {
        for trace in self
            .open
            .extract_if(.., |trace| trace.closing_ns() <= through_ns)
        {
            let start = trace.start;
            let trace = trace.close();
            self.closed.push(Closed {
                id: trace.id.clone(),
                start,
                closed_ns: trace.closed_ns,
            });
            closed.push(trace);
        }
    }

    /// Let go of the waiting rows that arrived `HOLD` before `now_ns`, and of the traces closed
    /// `CLOSED_KEPT` before it.
    fn forget(&mut self, now_ns: i64) {
        self.waiting
            .retain(|row| row.observed_ns > now_ns - HOLD_NS);
        self.closed
            .retain(|closed| closed.closed_ns > now_ns - CLOSED_KEPT_NS);
    }

    fn is_empty(&self) -> bool {
        self.open.is_empty() && self.waiting.is_empty() && self.closed.is_empty()
    }
}

/// A trace still open: what its rows gave so far, and what decides when it closes.
struct OpenTrace {
    id: String,
    /// Its prompt's order.
    start: Order,
    prompt_id: Option<String>,
    root_session_id: String,
    agent: Option<String>,
    user_id: Option<String>,
    repo: Option<String>,
    source_session_id: Option<String>,
    model: Option<(Order, String)>,
    ended_ns: i64,
    prompts: Vec<(Order, String)>,
    reply: Option<(Order, String)>,
    tools: Earliest,
    commands: Earliest,
    files: Earliest,
    tool_calls: i64,
    tool_failures: i64,
    /// When its newest row arrived, its first end signal, and the next trace's prompt.
    last_arrival_ns: i64,
    end_signal_ns: Option<i64>,
    next_prompt_ns: Option<i64>,
    /// A hash of each record it took. An exporter that resends a batch it timed out on stores its
    /// records again, and a read covers rows read before; a trace takes each record once, as it
    /// first arrived. Claude Code numbers its records; other agents' are told apart by what they
    /// hold.
    seen: HashSet<u64>,
}

impl OpenTrace {
    fn new(prompt: &Row) -> Self {
        let mut trace = OpenTrace {
            id: trace_id(prompt),
            start: prompt.order(),
            prompt_id: prompt.prompt_id.clone(),
            root_session_id: prompt.root_session_id.clone(),
            agent: prompt.agent.clone(),
            user_id: prompt.user_id.clone(),
            repo: prompt.repo.clone(),
            source_session_id: prompt.source_session_id.clone(),
            model: None,
            ended_ns: prompt.happened_ns,
            prompts: Vec::new(),
            reply: None,
            tools: Earliest::default(),
            commands: Earliest::default(),
            files: Earliest::default(),
            tool_calls: 0,
            tool_failures: 0,
            last_arrival_ns: prompt.observed_ns,
            end_signal_ns: None,
            next_prompt_ns: None,
            seen: HashSet::new(),
        };
        trace.take(prompt);
        trace
    }

    /// Whether `prompt` continues this trace: Claude Code keeps a turn's prompt ID for the prompts
    /// a user queues while it runs.
    fn is_continued_by(&self, prompt: &Row) -> bool {
        self.prompt_id.is_some() && self.prompt_id == prompt.prompt_id
    }

    /// Take `row`, unless it holds a record this trace took already.
    fn take(&mut self, row: &Row) {
        if !self.seen.insert(record_hash(row)) {
            return;
        }
        let at = row.order();
        self.last_arrival_ns = self.last_arrival_ns.max(row.observed_ns);
        self.ended_ns = self.ended_ns.max(row.happened_ns);
        if row.ends_trace() {
            let first = self.end_signal_ns.unwrap_or(row.observed_ns);
            self.end_signal_ns = Some(first.min(row.observed_ns));
        }
        if row.starts_trace()
            && let Some(text) = &row.prompt_text
        {
            match self.prompts.iter_mut().find(|(_, held)| held == text) {
                Some((first, _)) => *first = (*first).min(at),
                None => self.prompts.push((at, text.clone())),
            }
        }
        if row.is_top_level
            && let Some(text) = &row.response_text
            && is_newest(&self.reply, at)
        {
            self.reply = Some((at, clipped(text, DOCUMENT_TEXT_CHARS).to_owned()));
        }
        if let Some(model) = &row.model
            && is_newest(&self.model, at)
        {
            self.model = Some((at, model.clone()));
        }
        if let Some(tool) = row.mcp_tool.as_deref().or(row.tool_name.as_deref()) {
            self.tools.add(at, tool);
        }
        if let Some(command) = &row.command {
            self.commands
                .add(at, clipped(command, DOCUMENT_COMMAND_CHARS));
        }
        if let Some(file) = &row.file_path {
            self.files.add(at, file);
        }
        if row.kind == TOOL_RESULT {
            self.tool_calls += 1;
            self.tool_failures += i64::from(row.tool_failed);
        }
    }

    /// When it closes: `QUIET` after its newest row arrived, or `GRACE` after its end signal or the
    /// next trace's prompt arrived, whichever comes first.
    fn closing_ns(&self) -> i64 {
        [self.end_signal_ns, self.next_prompt_ns]
            .into_iter()
            .flatten()
            .map(|arrival| arrival + GRACE_NS)
            .fold(self.last_arrival_ns + QUIET_NS, i64::min)
    }

    fn close(self) -> Trace {
        let closed_ns = self.closing_ns();
        let mut prompts = self.prompts;
        prompts.sort_by_key(|(at, _)| *at);
        let prompts: Vec<String> = prompts.into_iter().map(|(_, text)| text).collect();
        Trace {
            id: self.id,
            root_session_id: self.root_session_id,
            agent: self.agent,
            user_id: self.user_id,
            repo: self.repo,
            source_session_id: self.source_session_id,
            model: self.model.map(|(_, model)| model),
            started_ns: self.start.0,
            ended_ns: self.ended_ns,
            closed_ns,
            prompts: prompts.join("\n\n"),
            reply: self.reply.map(|(_, reply)| reply),
            tools: self.tools.into_values(),
            commands: self.commands.into_values(),
            files: self.files.into_values(),
            tool_calls: self.tool_calls,
            tool_failures: self.tool_failures,
        }
    }
}

/// Whether a value that came at `at` is newer than `held`.
fn is_newest(held: &Option<(Order, String)>, at: Order) -> bool {
    held.as_ref().is_none_or(|(held_at, _)| *held_at <= at)
}

/// The distinct values a trace's rows hold, as many as its document lists: those that first
/// happened earliest, in that order. A value that turns out to have happened earlier takes its
/// place again, so these are the ones all its rows would give at once.
#[derive(Default)]
struct Earliest(Vec<(Order, String)>);

impl Earliest {
    fn add(&mut self, at: Order, value: &str) {
        let values = &mut self.0;
        match values.iter().position(|(_, held)| held == value) {
            Some(i) if values[i].0 <= at => return,
            Some(i) => {
                values.remove(i);
            }
            None if values.len() == DOCUMENT_LIST_ITEMS
                && values[DOCUMENT_LIST_ITEMS - 1].0 <= at =>
            {
                return;
            }
            None => {}
        }
        let i = values.partition_point(|(held_at, _)| *held_at <= at);
        values.insert(i, (at, value.to_owned()));
        values.truncate(DOCUMENT_LIST_ITEMS);
    }

    fn into_values(self) -> Vec<String> {
        self.0.into_iter().map(|(_, value)| value).collect()
    }
}

/// The ID of the trace `prompt` begins: its prompt ID, else its session and time.
fn trace_id(prompt: &Row) -> String {
    prompt
        .prompt_id
        .clone()
        .unwrap_or_else(|| format!("{}@{}", prompt.session_id, prompt.happened_ns))
}

/// A hash of what tells `row`'s record from others, whenever it arrived.
fn record_hash(row: &Row) -> u64 {
    let mut hasher = DefaultHasher::new();
    (
        &row.session_id,
        row.happened_ns,
        row.sequence,
        &row.kind,
        &row.event_name,
        &row.prompt_id,
        &row.tool_name,
        &row.command,
        &row.file_path,
    )
        .hash(&mut hasher);
    hasher.finish()
}

/// The text a trace is searched by, lexically and by its embedding: what was asked and answered,
/// then the tools it used, the commands it ran and the files it named. It holds nothing of the
/// session's identity or time, so a replayed trace reads the same on every pass.
pub fn document(trace: &Trace) -> String {
    let mut parts = vec![clipped(&trace.prompts, DOCUMENT_TEXT_CHARS).to_owned()];
    if let Some(reply) = &trace.reply {
        parts.push(format!("Answer: {}", clipped(reply, DOCUMENT_TEXT_CHARS)));
    }
    for (label, values, separator) in [
        ("Tools", &trace.tools, ", "),
        ("Commands", &trace.commands, "; "),
        ("Files", &trace.files, ", "),
    ] {
        if !values.is_empty() {
            parts.push(format!("{label}: {}", values.join(separator)));
        }
    }
    parts.retain(|part| !part.trim().is_empty());
    parts.join("\n\n")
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
            let Some(lease) = store.lease("indexer", &project, &mut stopping).await? else {
                return Ok(());
            };
            log!("indexer: holding the lease for {project}");
            let client = embedded_installation_client(&config.platform).await?;
            let head = main_head(&client, &project).await?;
            if !has_table(&head, TRACES).await? || !has_table(&head, POOL_TRACES).await? {
                log!("Demo search needs setup and embed-pool. Prompt search remains available.");
                wait(&mut stopping, Duration::from_secs(300)).await;
                return Ok(());
            }
            let pool = PoolVectors::read(&head).await?;
            log!("indexer: read {} embeddings of {POOL_TRACES}", pool.len());
            if pool.len() == 0 {
                log!("The demo pool has no vectors. The indexer will retry.");
                wait(&mut stopping, EVERY).await;
                return Ok(());
            }
            let embedder = Embedder::from_env()?;
            let mut indexer = Indexer::start(client, project.clone(), embedder, pool).await?;
            loop {
                lease.check_connection().await?;
                let Cycle {
                    written,
                    is_caught_up,
                } = indexer.cycle().await?;
                let Written {
                    traces,
                    pooled,
                    left_out,
                } = written;
                if traces + left_out > 0 {
                    log!(
                        "indexer: wrote {traces} traces, {pooled} with their pool trace's embedding; \
                         left out {left_out} played traces that copy no pool trace; holds {} open \
                         traces of {} conversations",
                        indexer.held.open_traces(),
                        indexer.held.conversations(),
                    );
                }
                // Catching up reads on without waiting.
                let pause = if is_caught_up { EVERY } else { Duration::ZERO };
                if wait(&mut stopping, pause).await {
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
    /// Every trace that closed by this arrival is in `traces` already.
    since: i64,
    /// The arrival through which `events` has been read, and the one by which every row had been
    /// stored when it was read: the next read starts after that.
    read_through: i64,
    stored_through: i64,
    /// The newest arrival found in `events`. Finding it scans every row after the last one found,
    /// so the indexer looks again only when its reads come within `MOST_READ` of it.
    newest_arrival: i64,
    held: Held,
}

/// What a cycle wrote, and whether it read everything that had arrived.
struct Cycle {
    written: Written,
    is_caught_up: bool,
}

/// The traces a cycle wrote, how many of them copy a pool trace's embedding, and how many played
/// traces it left out for copying none.
#[derive(Default)]
struct Written {
    traces: usize,
    pooled: usize,
    left_out: usize,
}

fn read_start(latest: Option<i64>, wall: i64) -> i64 {
    latest.unwrap_or(wall).min(wall) - LOOKBACK_NS
}

// Never advance past unread events. After a pause, allow time for late writes.
fn cycle_end(read: i64, latest: i64, wall: i64) -> i64 {
    if read < latest {
        return latest.min(read + MOST_READ_NS);
    }
    (wall - REREAD_NS).min(latest + QUIET_NS).max(read)
}

impl Indexer {
    /// An indexer that reads from `LOOKBACK` ago, for the traces open then, and writes those that
    /// close after the newest in `traces`.
    async fn start(
        client: Client,
        project: String,
        embedder: Embedder,
        pool: PoolVectors,
    ) -> Result<Self> {
        let head = main_head(&client, &project).await?;
        let events = head.table(LIVE).await?;
        let latest = newest(&events, "observed_time", None).await?;
        let read_from = read_start(
            latest,
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0),
        );
        let traces = traces_table(&head).await?;
        let since = newest(&traces, "closed_at", None)
            .await?
            .unwrap_or(read_from);
        Ok(Indexer {
            client,
            project,
            embedder,
            pool,
            since,
            read_through: read_from,
            stored_through: read_from,
            newest_arrival: latest.unwrap_or(read_from),
            held: Held::default(),
        })
    }

    /// Take what arrived since the last cycle, at most `MOST_READ` of it, and write the traces
    /// that closed by then. Rows that may have been stored since the last read are read again.
    async fn cycle(&mut self) -> Result<Cycle> {
        let head = main_head(&self.client, &self.project).await?;
        let traces = traces_table(&head).await?;
        let events = head.table(LIVE).await?;
        if self.newest_arrival - self.read_through <= MOST_READ_NS {
            let after = arrived_after(self.newest_arrival)?;
            if let Some(newer) = newest(&events, "observed_time", Some(after)).await? {
                self.newest_arrival = newer;
            }
        }
        let now = cycle_end(
            self.read_through,
            self.newest_arrival,
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0),
        );
        if now <= self.read_through {
            return Ok(Cycle {
                written: Written::default(),
                is_caught_up: true,
            });
        }
        let mut closed = Vec::new();
        self.take_arrived(&events, now, &mut closed).await?;
        self.read_through = now;
        self.stored_through = self
            .stored_through
            .max(now.min(self.newest_arrival - REREAD_NS));
        // A trace whose agent kept its prompt back, and that answered and called nothing, has
        // nothing to search by.
        let closing: Vec<(Trace, String)> = closed
            .into_iter()
            .filter(|trace| trace.closed_ns > self.since)
            .map(|trace| {
                let document = document(&trace);
                (trace, document)
            })
            .filter(|(_, document)| !document.is_empty())
            .collect();
        let written = self.write(&head, &traces, closing).await?;
        Ok(Cycle {
            written,
            is_caught_up: now >= self.newest_arrival,
        })
    }

    /// Take the rows of `events` that arrived after `stored_through` and by `now_ns`, a `MOST_READ`
    /// slice at a time, and close the traces that closed by `now_ns`, into `closed`.
    async fn take_arrived(
        &mut self,
        events: &Table,
        now_ns: i64,
        closed: &mut Vec<Trace>,
    ) -> Result<()> {
        let mut after = self.stored_through;
        while after < now_ns {
            let through = now_ns.min(after + MOST_READ_NS);
            let batches = arrived_rows(events, after, through).await?;
            self.held.take_all(&batches, closed)?;
            after = through;
        }
        self.held.close_by(now_ns, closed);
        Ok(())
    }

    /// Append `closing` to `traces` in one commit.
    async fn write(
        &self,
        head: &BranchHead,
        traces: &Table,
        closing: Vec<(Trace, String)>,
    ) -> Result<Written> {
        if closing.is_empty() {
            return Ok(Written::default());
        }
        let (batch, written) = self.trace_rows(closing).await?;
        if written.traces > 0 {
            let appended = traces.append((schema(), vec![batch])).await?;
            let mut commit = head
                .commit()
                .message(format!("Index {} traces", written.traces));
            commit.update_table(&appended)?;
            publish(commit).await?;
        }
        Ok(written)
    }

    /// `traces` and their documents as rows of `traces`, embedded, but the played traces that copy
    /// no pool trace; and what it wrote and left out.
    async fn trace_rows(&self, traces: Vec<(Trace, String)>) -> Result<(RecordBatch, Written)> {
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
    traces: &[Trace],
    documents: Vec<String>,
    vectors: &[Vec<f32>],
) -> Result<RecordBatch> {
    let text = |value: fn(&Trace) -> Option<String>| -> ArrayRef {
        Arc::new(StringArray::from(
            traces.iter().map(value).collect::<Vec<_>>(),
        ))
    };
    let time = |value: fn(&Trace) -> i64| -> ArrayRef {
        Arc::new(TimestampNanosecondArray::from(
            traces.iter().map(value).collect::<Vec<_>>(),
        ))
    };
    let count = |value: fn(&Trace) -> i64| -> ArrayRef {
        Arc::new(Int64Array::from(
            traces.iter().map(value).collect::<Vec<_>>(),
        ))
    };
    let columns: Vec<ArrayRef> = vec![
        text(|trace| Some(trace.id.clone())),
        text(|trace| Some(trace.root_session_id.clone())),
        text(|trace| trace.agent.clone()),
        text(|trace| trace.user_id.clone()),
        text(|trace| trace.repo.clone()),
        text(|trace| trace.model.clone()),
        time(|trace| trace.started_ns),
        time(|trace| trace.ended_ns),
        time(|trace| trace.closed_ns),
        text(|trace| Some(clipped(&trace.prompts, SHOWN_CHARS).to_owned())),
        text(|trace| Some(clipped(trace.reply.as_deref()?, SHOWN_CHARS).to_owned())),
        Arc::new(StringArray::from(documents)),
        count(|trace| trace.tool_calls),
        count(|trace| trace.tool_failures),
        text(|trace| trace.source_session_id.clone()),
        embedding_column(vectors),
    ];
    Ok(RecordBatch::try_new(schema(), columns)?)
}

/// What the indexer carries from one cycle to the next: each conversation as it is cut.
#[derive(Default)]
struct Held {
    conversations: HashMap<String, Conversation>,
}

impl Held {
    /// Take the rows of `batches` in the order they arrived. The traces they close go to
    /// `closed`.
    fn take_all(&mut self, batches: &[RecordBatch], closed: &mut Vec<Trace>) -> Result<()> {
        let columns = batches
            .iter()
            .map(RowColumns::of)
            .collect::<Result<Vec<_>>>()?;
        let mut arrived: Vec<((i64, i64), usize, usize)> = Vec::new();
        for (batch, of_batch) in columns.iter().enumerate() {
            arrived
                .extend((0..of_batch.len()).filter_map(|i| Some((of_batch.arrival(i)?, batch, i))));
        }
        arrived.sort_unstable();
        for (_, batch, i) in arrived {
            if let Some(row) = columns[batch].row(i) {
                self.take(&row, closed);
            }
        }
        Ok(())
    }

    fn take(&mut self, row: &Row, closed: &mut Vec<Trace>) {
        self.conversations
            .entry(row.root_session_id.clone())
            .or_default()
            .take(row, closed);
    }

    /// Close the traces that closed by `now_ns`, into `closed`, and let go of what no trace can
    /// take any more.
    fn close_by(&mut self, now_ns: i64, closed: &mut Vec<Trace>) {
        self.conversations.retain(|_, conversation| {
            conversation.close_by(now_ns, closed);
            conversation.forget(now_ns);
            !conversation.is_empty()
        });
    }

    fn open_traces(&self) -> usize {
        self.conversations
            .values()
            .map(|conversation| conversation.open.len())
            .sum()
    }

    fn conversations(&self) -> usize {
        self.conversations.len()
    }
}

/// `head`'s `traces`, which setup creates.
async fn traces_table(head: &BranchHead) -> Result<Table> {
    if !has_table(head, TRACES).await? {
        return Err(anyhow!("{TRACES} is missing; run setup"));
    }
    Ok(head.table(TRACES).await?)
}

/// The rows of `events` that arrived after `after_ns` and by `through_ns`, as the batches a scan
/// gives them in.
async fn arrived_rows(events: &Table, after_ns: i64, through_ns: i64) -> Result<Vec<RecordBatch>> {
    let arrived = expr::and(
        arrived_after(after_ns)?,
        expr::lt_eq(expr::col("observed_time"), timestamp_literal(through_ns)?),
    );
    let scan = events
        .scan(ScanOptions {
            columns: Some(ROW_COLUMNS.map(str::to_owned).to_vec()),
            filter: Some(expression(arrived)?),
            ..ScanOptions::default()
        })
        .await?;
    read_batches(scan).await
}

fn arrived_after(nanos: i64) -> Result<Expr> {
    Ok(expr::gt(
        expr::col("observed_time"),
        timestamp_literal(nanos)?,
    ))
}

/// `batch`'s rows of `ROW_COLUMNS`, without those of no conversation.
pub fn rows_of(batch: &RecordBatch) -> Result<Vec<Row>> {
    let columns = RowColumns::of(batch)?;
    Ok((0..columns.len()).filter_map(|i| columns.row(i)).collect())
}

/// The text columns of a row, in the order `RowColumns::row` reads them.
const ROW_TEXTS: [&str; 14] = [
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
];

/// A batch's `ROW_COLUMNS`, read a row at a time.
struct RowColumns<'a> {
    observed: Vec<Option<i64>>,
    happened: Vec<Option<i64>>,
    sequence: Vec<Option<i64>>,
    root: StringArray,
    session: StringArray,
    parent: StringArray,
    failed: &'a BooleanArray,
    texts: Vec<StringArray>,
}

impl<'a> RowColumns<'a> {
    fn of(batch: &'a RecordBatch) -> Result<Self> {
        let text = |name: &str| -> Result<StringArray> { strings(column(batch, name)?.as_ref()) };
        let times =
            |name: &str| -> Result<Vec<Option<i64>>> { i64_values(column(batch, name)?.as_ref()) };
        Ok(RowColumns {
            observed: times("observed_time")?,
            happened: times("event_time")?,
            sequence: times("sequence")?,
            root: text("root_session_id")?,
            session: text("session_id")?,
            parent: text("parent_session_id")?,
            failed: column(batch, "tool_failed")?.as_boolean(),
            texts: ROW_TEXTS
                .iter()
                .map(|name| text(name))
                .collect::<Result<_>>()?,
        })
    }

    fn len(&self) -> usize {
        self.observed.len()
    }

    /// When row `i` arrived, then when it happened, unless it is of no conversation.
    fn arrival(&self, i: usize) -> Option<(i64, i64)> {
        let observed_ns = self.observed[i].filter(|_| self.root.is_valid(i))?;
        Some((observed_ns, self.happened[i].unwrap_or(observed_ns)))
    }

    /// Row `i`, unless it is of no conversation.
    fn row(&self, i: usize) -> Option<Row> {
        let (observed_ns, happened_ns) = self.arrival(i)?;
        let value = |array: &StringArray| array.is_valid(i).then(|| array.value(i).to_owned());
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
        ] = std::array::from_fn(|index| value(&self.texts[index]));
        Some(Row {
            observed_ns,
            happened_ns,
            root_session_id: self.root.value(i).to_owned(),
            session_id: value(&self.session).unwrap_or_default(),
            sequence: self.sequence[i],
            is_top_level: !self.parent.is_valid(i),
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
            tool_failed: self.failed.is_valid(i) && self.failed.value(i),
            command,
            file_path,
            mcp_tool,
            source_session_id,
        })
    }
}

/// The newest value of the timestamp `name` in `table`, among the rows `filter` keeps.
pub(crate) async fn newest(table: &Table, name: &str, filter: Option<Expr>) -> Result<Option<i64>> {
    let scan = table
        .scan(ScanOptions {
            columns: Some(vec![name.to_owned()]),
            filter: filter.map(expression).transpose()?,
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates: vec![max(name, name)],
                groups: Vec::new(),
                max_groups: None,
                order_by: None,
                limit: None,
            })),
            ..ScanOptions::default()
        })
        .await?;
    let groups = read_all(scan).await?;
    Ok(i64_values(column(&groups, name)?.as_ref())?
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

    #[test]
    fn a_paused_demo_indexes_the_last_sample_and_closes_the_final_prompt() {
        let latest = 600 * MIN;
        let wall = latest + 7 * 60 * MIN;
        assert!(read_start(Some(latest), wall) < latest - 15 * MIN);
        assert_eq!(cycle_end(latest - 2 * MIN, latest, wall), latest - MIN);
        assert_eq!(cycle_end(latest, latest, latest + MIN), latest);
        let end = cycle_end(latest, latest, wall);
        assert_eq!(end, latest + QUIET_NS);
        assert_eq!(closed_traces(&[prompt(600, "last")], end).len(), 1);
        assert_eq!(cycle_end(end, latest, wall + MIN), end);
    }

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
        let asked = |at_min: i64, text: &str| Row {
            prompt_text: Some(text.to_owned()),
            ..prompt(at_min, "a")
        };
        let rows = [
            row(0, TOOL_RESULT),
            asked(1, "fix it"),
            asked(2, "and test it"),
            row(3, TOOL_RESULT),
        ];
        let traces = closed_traces(&rows, 20 * MIN);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].prompts, "fix it\n\nand test it");
        assert_eq!(traces[0].tool_calls, 1);
        assert_eq!(traces[0].closed_ns, 13 * MIN);
    }

    #[test]
    fn rows_after_a_quiet_close_stay_out_of_the_trace() {
        let rows = [prompt(0, "a"), row(1, TOOL_RESULT), row(15, TOOL_RESULT)];
        let traces = closed_traces(&rows, 30 * MIN);
        assert_eq!(traces[0].closed_ns, 11 * MIN);
        assert_eq!(traces[0].tool_calls, 1);
    }

    #[test]
    fn a_document_lists_the_values_that_happened_first_whatever_order_they_arrive_in() {
        let file = |at_s: i64, arrived_min: i64, path: &str| Row {
            happened_ns: at_s * NS_PER_S,
            file_path: Some(path.to_owned()),
            ..row(arrived_min, TOOL_RESULT)
        };
        let mut rows = vec![prompt(0, "a")];
        rows.extend((0..DOCUMENT_LIST_ITEMS as i64).map(|i| file(10 + i, 1, &format!("f{i}"))));
        // Stored late, but read before every other file.
        rows.push(file(5, 2, "early"));
        rows.push(file(60, 2, "late"));
        let traces = closed_traces(&rows, 30 * MIN);
        assert_eq!(traces[0].files.len(), DOCUMENT_LIST_ITEMS);
        assert_eq!(traces[0].files[0], "early");
        assert!(!traces[0].files.iter().any(|path| path == "late"));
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
        assert_eq!(traces[1].tool_calls, 1);
    }

    #[test]
    fn a_subagent_reply_does_not_end_the_trace() {
        let mut reply = row(2, "response");
        reply.event_name = Some(CODEX_FINAL_ANSWER.to_owned());
        reply.is_top_level = false;
        let rows = [prompt(0, "a"), reply];
        assert_eq!(closed(&rows, 5), []);
    }

    #[test]
    fn traces_cut_a_minute_at_a_time_are_those_cut_at_once() {
        let other = |row: Row| Row {
            root_session_id: "t".to_owned(),
            session_id: "t".to_owned(),
            ..row
        };
        let rows = [
            prompt(0, "a"),
            row(2, TOOL_RESULT),
            row(3, INTERACTION),
            prompt(20, "b"),
            row(21, TOOL_RESULT),
            // Sent again after its export timed out.
            Row {
                observed_ns: 22 * MIN,
                ..row(21, TOOL_RESULT)
            },
            prompt(25, "c"),
            prompt(26, "c"),
            row(27, TOOL_RESULT),
            row(45, TOOL_RESULT),
            // Stored before the prompt that began its turn.
            other(Row {
                happened_ns: 60 * MIN + 30 * NS_PER_S,
                ..row(60, TOOL_RESULT)
            }),
            other(Row {
                observed_ns: 61 * MIN,
                ..prompt(60, "d")
            }),
            other(row(62, INTERACTION)),
        ];
        let summary = |trace: &Trace| {
            let document = document(trace);
            (
                trace.id.clone(),
                trace.closed_ns / MIN,
                trace.tool_calls,
                document,
            )
        };
        let mut held = Held::default();
        let mut by_minute = Vec::new();
        for minute in 1..=80 {
            let now = minute * MIN;
            // Each read covers the rows of the last `REREAD` again.
            let mut read: Vec<&Row> = rows
                .iter()
                .filter(|row| row.observed_ns > now - MIN - REREAD_NS && row.observed_ns <= now)
                .collect();
            read.sort_by_key(|row| (row.observed_ns, row.happened_ns));
            let mut closed = Vec::new();
            for row in read {
                held.take(row, &mut closed);
            }
            held.close_by(now, &mut closed);
            by_minute.extend(closed.iter().map(summary));
        }
        let mut at_once: Vec<_> = ["s", "t"]
            .into_iter()
            .flat_map(|conversation| {
                let of: Vec<Row> = rows
                    .iter()
                    .filter(|row| row.root_session_id == conversation)
                    .cloned()
                    .collect();
                closed_traces(&of, 80 * MIN)
                    .iter()
                    .map(summary)
                    .collect::<Vec<_>>()
            })
            .collect();
        by_minute.sort();
        at_once.sort();
        assert_eq!(at_once.len(), 4);
        assert_eq!(by_minute, at_once);
        // The row stored before its prompt joined it, once though it was read twice.
        assert_eq!(at_once[3].2, 1);
        assert_eq!(held.conversations(), 0);
    }
}
