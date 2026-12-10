//! Datasets: the sessions a filter picks, saved as a named, versioned Spiral table in the viewer's
//! Project, for eval sets and replay environments.
//!
//! A dataset is the root table `dataset_<name>`, with one row per session (a top-level agent
//! session and its subagents): its ID and three ordered lists, the shape eval harnesses take a
//! trajectory in.
//!
//! - `events`: the session's `events` rows in the filter's range, in the order the agent recorded
//!   them, with every column but the replay's bookkeeping and `root_session_id`, which is the
//!   row's `session_id`;
//! - `messages`: its uploaded transcript, all of it rather than the range's part, each message
//!   once, in the order they were written, empty when none was uploaded;
//! - `attachments`: the images those messages carry, each a reference to its row of the
//!   Project's `attachments` table (the session and the image's SHA-256 digest). A blob belongs to
//!   the table that stored it, so the dataset names it rather than copying its bytes.
//!
//! Saving a name again writes the table's next version with only the new selection, in one
//! commit with a row of the `datasets` manifest, which records each version: who saved it, when,
//! the filter, and how many sessions it matched and kept. A version is read as
//! `dataset_<name>@v<version>`.
//!
//! The viewer's own credential picks and reads the sessions, so a dataset holds only what they
//! can read. The Application's installation in their Organization writes it, after Spiral's
//! permission check says they may write the Project, as connecting a Project does: the backend
//! uses the viewer's token only to read and check.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Result, anyhow};
use arrow_array::{
    Array, ArrayRef, Int64Array, ListArray, RecordBatch, StringArray, StructArray,
    TimestampNanosecondArray, UInt32Array, new_empty_array, new_null_array,
};
use arrow_buffer::OffsetBuffer;
use arrow_cast::cast;
use arrow_schema::{DataType, Field, FieldRef, Fields, Schema, SchemaRef, TimeUnit};
use arrow_select::take::take;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spiral::emit::{Aggregate, Emit};
use spiral::expr::{self, Expr};
use spiral::{BranchHead, Client, Commit, PublishError, ScanOptions, Table, TableWrite};

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::conversations::is_error;
use crate::events;
use crate::ingest::admit_change;
use crate::log;
use crate::platform::{LIVE, has_table, main_head};
use crate::projects::ProjectScope;
use crate::reads::{expression, named, read_table, timestamp_literal};
use crate::selection::{Selection, any_of, count, is_truncated, max};
use crate::server::{ApiError, AppState};
use crate::slices::{RECORD_BATCH_BYTES, record_batches};
use crate::transcripts::{self, ATTACHMENTS, TRANSCRIPT, read_transcript_table};

/// The table that records every saved version of every dataset of a Project.
pub const MANIFEST: &str = "datasets";
/// What a dataset's root name starts with: it keeps datasets apart from the Project's other
/// tables, and a name the viewer types from naming them.
const TABLE_PREFIX: &str = "dataset_";
/// The most sessions a dataset keeps, the most recently active the filter matches. A save reads
/// and writes them within one request, so this bounds its time and the bytes it writes.
const MAX_SESSIONS: usize = 500;
/// Sessions read and written at a time: a session's full transcript can hold megabytes of tool
/// output, so this bounds the memory a save holds.
const SESSIONS_PER_READ: usize = 20;
/// The most sessions the pick tells apart; a range with more is refused rather than cut.
const MAX_CANDIDATES: u32 = 100_000;
/// How many times a save is written before it fails: saves to one Project can race to update
/// the manifest.
const SAVE_ATTEMPTS: u32 = 3;
/// How many times a publication whose outcome is unknown is sent again.
const PUBLISH_RESENDS: u32 = 3;
/// The longest dataset name.
const MAX_NAME: usize = 48;
/// The longest agent, person or repository a filter names.
const MAX_VALUE: usize = 256;
const NS_PER_MS: i64 = 1_000_000;

/// The `events` columns a dataset leaves out: the replay's bookkeeping, `root_session_id`, which
/// is the row's own `session_id`, and what ingest reads out of a tool call's input and attributes,
/// which the dataset's events carry.
const EVENT_COLUMNS_LEFT_OUT: [&str; 8] = [
    "root_session_id",
    "batch_seq",
    "replay_pass",
    "source_session_id",
    "command",
    "program",
    "mcp_server",
    "mcp_tool",
];
/// The `transcript` columns a message leaves out: its session is the row's, and its agent is in
/// the session's events.
const MESSAGE_COLUMNS_LEFT_OUT: [&str; 2] = ["session_id", "agent"];
/// The `attachments` columns that reference an image: with the row's session, they name its row
/// of `attachments`, which holds the bytes.
const ATTACHMENT_COLUMNS: [&str; 4] = ["message_uuid", "digest", "media_type", "size"];

/// Which sessions a dataset holds: those with `events` rows observed from `from_ms` up to
/// `to_ms` that match every other field it names. An absent predicate keeps both kinds.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Filter {
    pub from_ms: i64,
    pub to_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The person, as agents report them in `user_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Whether a tool or a model request failed in the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_failures: Option<bool>,
    /// Whether the session's transcript was uploaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_full_transcript: Option<bool>,
}

impl Filter {
    fn validate(&self) -> Result<(), ApiError> {
        if self.from_ms >= self.to_ms {
            return Err(ApiError::unprocessable(
                "filter",
                "value_error",
                "fromMs must be before toMs",
            ));
        }
        for (field, value) in [
            ("agent", &self.agent),
            ("person", &self.person),
            ("repo", &self.repo),
        ] {
            if value
                .as_deref()
                .is_some_and(|value| value.is_empty() || value.len() > MAX_VALUE)
            {
                return Err(ApiError::unprocessable(
                    field,
                    "value_error",
                    format!("{field} names 1 to {MAX_VALUE} characters, or is left out"),
                ));
            }
        }
        Ok(())
    }

    /// The `events` rows a session's trajectory takes: those in the range, whatever their agent,
    /// person or repository, which not every row reports.
    fn range(&self) -> Result<Expr> {
        let selection = Selection {
            from_ms: self.from_ms,
            to_ms: self.to_ms,
            agent: None,
            user: None,
            repo: None,
        };
        selection.filter()
    }

    /// The `events` rows the filter's sessions are picked by.
    fn rows(&self) -> Result<Expr> {
        let selection = Selection {
            from_ms: self.from_ms,
            to_ms: self.to_ms,
            agent: self.agent.clone(),
            user: self.person.clone(),
            repo: self.repo.clone(),
        };
        selection.filter()
    }

    /// The transcript messages written in the filter's range.
    fn messages(&self) -> Result<Expr> {
        Ok(expr::and(
            expr::gt_eq(
                expr::col("timestamp"),
                timestamp_literal(self.from_ms.saturating_mul(NS_PER_MS))?,
            ),
            expr::lt(
                expr::col("timestamp"),
                timestamp_literal(self.to_ms.saturating_mul(NS_PER_MS))?,
            ),
        ))
    }
}

/// `POST /datasets`: a name and the filter that picks its sessions.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveRequest {
    name: String,
    filter: Filter,
}

/// Whether `name` can name a dataset: a lowercase letter, then lowercase letters, digits and
/// underscores, so that its table's name needs no quoting.
fn is_dataset_name(name: &str) -> bool {
    (1..=MAX_NAME).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn table_name(name: &str) -> String {
    format!("{TABLE_PREFIX}{name}")
}

/// The fields of a session's events.
fn event_fields() -> Fields {
    without_columns(&events::schema(), &EVENT_COLUMNS_LEFT_OUT)
}

/// The fields of a session's transcript messages.
fn message_fields() -> Fields {
    without_columns(&transcripts::transcript_schema(), &MESSAGE_COLUMNS_LEFT_OUT)
}

/// The fields of a reference to an image of a session.
fn attachment_fields() -> Fields {
    let schema = transcripts::attachments_schema();
    ATTACHMENT_COLUMNS
        .iter()
        .map(|name| {
            Arc::new(
                schema
                    .field_with_name(name)
                    .expect("an attachments column")
                    .clone(),
            )
        })
        .collect()
}

fn without_columns(schema: &Schema, left_out: &[&str]) -> Fields {
    schema
        .fields()
        .iter()
        .filter(|field| !left_out.contains(&field.name().as_str()))
        .map(|field| Arc::new(field.as_ref().clone().with_nullable(true)))
        .collect()
}

fn list_of(name: &str, fields: Fields) -> Field {
    Field::new(
        name,
        DataType::List(Arc::new(Field::new("item", DataType::Struct(fields), true))),
        false,
    )
}

/// The columns of a dataset, in order.
pub fn dataset_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("session_id", DataType::Utf8, false),
        list_of("events", event_fields()),
        list_of("messages", message_fields()),
        list_of("attachments", attachment_fields()),
    ]))
}

/// The columns of the manifest, in order: one row per saved version.
pub fn manifest_schema() -> SchemaRef {
    let text = |name: &str| Field::new(name, DataType::Utf8, false);
    Arc::new(Schema::new(vec![
        text("name"),
        // The version's ID as 32 hexadecimal digits, as a `@v` address takes it.
        text("version"),
        Field::new("sessions", DataType::Int64, false),
        // The sessions the filter matched, of which the dataset kept the most recent
        // `MAX_SESSIONS`.
        Field::new("matched", DataType::Int64, false),
        text("created_by"),
        Field::new(
            "created_at",
            DataType::Timestamp(TimeUnit::Nanosecond, None),
            false,
        ),
        // The filter, as `POST /datasets` took it.
        text("filter"),
    ]))
}

/// A session the filter's rows touch: its newest row, and how many of its rows failed.
#[derive(Debug)]
struct Candidate {
    id: String,
    last_seen: i64,
    failures: i64,
}

/// The sessions a dataset keeps, most recently active first, and how many matched.
#[derive(Debug, PartialEq)]
struct Picked {
    ids: Vec<String>,
    matched: usize,
}

/// The `candidates` that match `filter`'s session predicates, most recently active first, at
/// most `MAX_SESSIONS`. `with_transcript` holds the sessions with an uploaded transcript.
fn pick(
    mut candidates: Vec<Candidate>,
    with_transcript: &HashSet<String>,
    filter: &Filter,
) -> Picked {
    candidates.retain(|candidate| {
        let failures_match = filter
            .has_failures
            .is_none_or(|wanted| wanted == (candidate.failures > 0));
        let transcript_match = filter
            .has_full_transcript
            .is_none_or(|wanted| wanted == with_transcript.contains(&candidate.id));
        failures_match && transcript_match
    });
    candidates.sort_by(|a, b| {
        Reverse(a.last_seen)
            .cmp(&Reverse(b.last_seen))
            .then_with(|| a.id.cmp(&b.id))
    });
    Picked {
        matched: candidates.len(),
        ids: candidates
            .into_iter()
            .take(MAX_SESSIONS)
            .map(|c| c.id)
            .collect(),
    }
}

/// The sessions whose rows in `filter` the viewer's `events` holds, each with its newest row and
/// failures. Refused when the range holds more than `MAX_CANDIDATES`.
async fn candidates(events: &Table, filter: &Filter) -> Result<Vec<Candidate>, ApiError> {
    let read = async {
        let scan = events
            .scan(ScanOptions {
                projection: Some(vec![
                    named("root_session_id", expr::col("root_session_id"))?,
                    named("observed_time", expr::col("observed_time"))?,
                    named(
                        "failed",
                        expr::case_when(vec![(is_error(), expr::col("kind"))], None)
                            .expect("one branch"),
                    )?,
                ]),
                filter: Some(expression(filter.rows()?)?),
                emit: Some(Emit::Aggregate(Aggregate {
                    aggregates: vec![
                        max("last_seen", "observed_time"),
                        count("failures", "failed"),
                    ],
                    groups: vec!["root_session_id".to_owned()],
                    max_groups: Some(MAX_CANDIDATES),
                })),
                ..ScanOptions::default()
            })
            .await?;
        anyhow::Ok(read_all(scan).await?)
    };
    let groups = read.await.map_err(ApiError::internal)?;
    if is_truncated(&groups).map_err(ApiError::internal)? {
        return Err(ApiError::new(
            422,
            format!("The range holds more than {MAX_CANDIDATES} sessions; pick a shorter one."),
        ));
    }
    let shaped = || -> Result<Vec<Candidate>> {
        let ids = strings(column(&groups, "root_session_id")?.as_ref())?;
        let last_seen = i64_values(column(&groups, "last_seen")?.as_ref())?;
        let failures = i64_values(column(&groups, "failures")?.as_ref())?;
        Ok((0..groups.num_rows())
            .filter(|i| ids.is_valid(*i))
            .map(|i| Candidate {
                id: ids.value(i).to_owned(),
                last_seen: last_seen[i].unwrap_or(i64::MIN),
                failures: failures[i].unwrap_or(0),
            })
            .collect())
    };
    shaped().map_err(ApiError::internal)
}

/// The sessions with transcript messages written in `filter`'s range.
async fn transcript_sessions(transcript: &Table, filter: &Filter) -> Result<HashSet<String>> {
    let scan = transcript
        .scan(ScanOptions {
            projection: Some(vec![named("session_id", expr::col("session_id"))?]),
            filter: Some(expression(filter.messages()?)?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates: Vec::new(),
                groups: vec!["session_id".to_owned()],
                max_groups: Some(MAX_CANDIDATES),
            })),
            ..ScanOptions::default()
        })
        .await?;
    let groups = read_all(scan).await?;
    let ids = strings(column(&groups, "session_id")?.as_ref())?;
    Ok(ids.iter().flatten().map(str::to_owned).collect())
}

/// The Project's tables a save reads, as the viewer reads them.
struct Sources {
    events: Table,
    /// The `events` columns the dataset's events take that this Project's table has: a table
    /// created before a column existed lacks it.
    event_columns: Vec<String>,
    /// Absent in a Project that never took a transcript.
    transcript: Option<Table>,
    attachments: Option<Table>,
}

impl Sources {
    async fn open(state: &AppState, headers: &HeaderMap, project: &str) -> Result<Self, ApiError> {
        let (events, transcript, attachments) = tokio::try_join!(
            read_table(state, headers, project, LIVE),
            read_transcript_table(state, headers, project, TRANSCRIPT),
            read_transcript_table(state, headers, project, ATTACHMENTS),
        )?;
        let schema = events.schema().await.map_err(ApiError::internal)?;
        let mut event_columns: Vec<String> = event_fields()
            .iter()
            .map(|field| field.name().clone())
            .filter(|name| schema.field_with_name(name).is_ok())
            .collect();
        event_columns.push("root_session_id".to_owned());
        Ok(Self {
            events,
            event_columns,
            transcript,
            attachments,
        })
    }

    /// The dataset rows of sessions `ids`, in that order.
    async fn rows(&self, filter: &Filter, ids: &[String]) -> Result<RecordBatch> {
        let (events, messages, images) = tokio::try_join!(
            self.events_of(filter, ids),
            read_of(self.transcript.as_ref(), ids, transcript_columns()),
            read_of(
                self.attachments.as_ref(),
                ids,
                ["session_id"]
                    .into_iter()
                    .chain(ATTACHMENT_COLUMNS)
                    .map(str::to_owned)
                    .collect(),
            ),
        )?;
        shape(ids, &events, messages.as_ref(), images.as_ref())
    }

    async fn events_of(&self, filter: &Filter, ids: &[String]) -> Result<RecordBatch> {
        let scan = self
            .events
            .scan(ScanOptions {
                columns: Some(self.event_columns.clone()),
                filter: Some(expression(expr::and(
                    filter.range()?,
                    of_sessions("root_session_id", ids),
                ))?),
                ..ScanOptions::default()
            })
            .await?;
        read_all(scan).await
    }
}

fn transcript_columns() -> Vec<String> {
    ["session_id"]
        .into_iter()
        .map(str::to_owned)
        .chain(message_fields().iter().map(|field| field.name().clone()))
        .collect()
}

/// `columns` of `table`'s rows of sessions `ids`, or none when there is no such table.
async fn read_of(
    table: Option<&Table>,
    ids: &[String],
    columns: Vec<String>,
) -> Result<Option<RecordBatch>> {
    let Some(table) = table else {
        return Ok(None);
    };
    let scan = table
        .scan(ScanOptions {
            columns: Some(columns),
            filter: Some(expression(of_sessions("session_id", ids))?),
            ..ScanOptions::default()
        })
        .await?;
    Ok(Some(read_all(scan).await?))
}

/// Whether `column` equals one of `ids`, which a pick never leaves empty.
fn of_sessions(column: &str, ids: &[String]) -> Expr {
    any_of(column, ids).expect("a read names its sessions")
}

/// The dataset rows of sessions `ids`, in that order, from their `events` rows, and their
/// `messages` and `images` when the Project has transcript tables.
fn shape(
    ids: &[String],
    events: &RecordBatch,
    messages: Option<&RecordBatch>,
    images: Option<&RecordBatch>,
) -> Result<RecordBatch> {
    let events_list = nested(
        events,
        "root_session_id",
        ids,
        recorded_order(events)?,
        &event_fields(),
    )?;
    let messages_list = match messages {
        Some(rows) => nested(
            rows,
            "session_id",
            ids,
            written_order(rows)?,
            &message_fields(),
        )?,
        None => empty_lists(ids.len(), &message_fields()),
    };
    let attachments_list = match images {
        Some(rows) => nested(
            rows,
            "session_id",
            ids,
            each_image_once(rows)?,
            &attachment_fields(),
        )?,
        None => empty_lists(ids.len(), &attachment_fields()),
    };
    Ok(RecordBatch::try_new(
        dataset_schema(),
        vec![
            Arc::new(StringArray::from_iter_values(ids)),
            events_list,
            messages_list,
            attachments_list,
        ],
    )?)
}

/// Events `rows` in the order their agent recorded them: an export's rows share their arrival,
/// so the agent's own time orders them, then its sequence.
fn recorded_order(rows: &RecordBatch) -> Result<Vec<usize>> {
    let happened = i64_values(column(rows, "event_time")?.as_ref())?;
    let observed = i64_values(column(rows, "observed_time")?.as_ref())?;
    let sequence = match rows.column_by_name("sequence") {
        Some(sequence) => i64_values(sequence.as_ref())?,
        None => vec![None; rows.num_rows()],
    };
    let mut order: Vec<usize> = (0..rows.num_rows()).collect();
    order.sort_by_key(|i| {
        (
            happened[*i].or(observed[*i]).unwrap_or(i64::MAX),
            sequence[*i].unwrap_or(0),
            *i,
        )
    });
    Ok(order)
}

/// Transcript `rows` in the order they were written, each message once, the first stored: an
/// upload sent again stores its messages again.
fn written_order(rows: &RecordBatch) -> Result<Vec<usize>> {
    let times = i64_values(column(rows, "timestamp")?.as_ref())?;
    let uuids = strings(column(rows, "message_uuid")?.as_ref())?;
    let mut order: Vec<usize> = (0..rows.num_rows()).collect();
    order.sort_by_key(|i| (times[*i].unwrap_or(i64::MAX), *i));
    let mut seen = HashSet::new();
    order.retain(|i| uuids.is_valid(*i) && seen.insert(uuids.value(*i)));
    Ok(order)
}

/// Attachment `rows` with each session's image once, the first stored.
fn each_image_once(rows: &RecordBatch) -> Result<Vec<usize>> {
    let sessions = strings(column(rows, "session_id")?.as_ref())?;
    let digests = strings(column(rows, "digest")?.as_ref())?;
    let mut seen = HashSet::new();
    Ok((0..rows.num_rows())
        .filter(|i| {
            sessions.is_valid(*i)
                && digests.is_valid(*i)
                && seen.insert((sessions.value(*i), digests.value(*i)))
        })
        .collect())
}

/// One list per session of `ids`: the rows of `order` whose `key` names that session, in that
/// order, as structs of `fields`. A field `rows` lacks is null.
fn nested(
    rows: &RecordBatch,
    key: &str,
    ids: &[String],
    order: Vec<usize>,
    fields: &Fields,
) -> Result<ArrayRef> {
    let keys = strings(column(rows, key)?.as_ref())?;
    let mut of_session: HashMap<&str, Vec<u32>> = HashMap::new();
    for i in order {
        if keys.is_valid(i) {
            of_session
                .entry(keys.value(i))
                .or_default()
                .push(u32::try_from(i)?);
        }
    }
    let mut taken = Vec::new();
    let mut lengths = Vec::with_capacity(ids.len());
    for id in ids {
        let rows_of = of_session.get(id.as_str()).map_or(&[][..], Vec::as_slice);
        taken.extend_from_slice(rows_of);
        lengths.push(rows_of.len());
    }
    let taken = UInt32Array::from(taken);
    let columns = fields
        .iter()
        .map(|field| match rows.column_by_name(field.name()) {
            Some(values) => Ok(cast(&take(values, &taken, None)?, field.data_type())?),
            None => Ok(new_null_array(field.data_type(), taken.len())),
        })
        .collect::<Result<Vec<ArrayRef>>>()?;
    let items = StructArray::try_new(fields.clone(), columns, None)?;
    Ok(Arc::new(ListArray::try_new(
        item_field(fields),
        OffsetBuffer::from_lengths(lengths),
        Arc::new(items),
        None,
    )?))
}

fn item_field(fields: &Fields) -> FieldRef {
    Arc::new(Field::new("item", DataType::Struct(fields.clone()), true))
}

/// `count` empty lists of structs of `fields`.
fn empty_lists(count: usize, fields: &Fields) -> ArrayRef {
    Arc::new(ListArray::new(
        item_field(fields),
        OffsetBuffer::new_zeroed(count),
        new_empty_array(&DataType::Struct(fields.clone())),
        None,
    ))
}

/// One saved version, as the manifest records it.
#[derive(Debug)]
struct Version {
    name: String,
    version: String,
    sessions: i64,
    matched: i64,
    created_by: String,
    created_at_ns: i64,
    filter: String,
}

impl Version {
    fn row(&self) -> Result<RecordBatch> {
        let text = |value: &str| -> ArrayRef { Arc::new(StringArray::from(vec![value])) };
        Ok(RecordBatch::try_new(
            manifest_schema(),
            vec![
                text(&self.name),
                text(&self.version),
                Arc::new(Int64Array::from(vec![self.sessions])),
                Arc::new(Int64Array::from(vec![self.matched])),
                text(&self.created_by),
                Arc::new(TimestampNanosecondArray::from(vec![self.created_at_ns])),
                text(&self.filter),
            ],
        )?)
    }

    fn json(&self) -> Value {
        json!({
            "version": self.version,
            "sessions": self.sessions,
            "matched": self.matched,
            "createdBy": self.created_by,
            "createdAt": self.created_at_ns / NS_PER_MS,
            "filter": serde_json::from_str::<Value>(&self.filter).unwrap_or(Value::Null),
        })
    }
}

/// Whether `table` has exactly `schema`'s columns: a table of that name that something else
/// made is not written over.
async fn has_columns_of(table: &Table, schema: &Schema) -> Result<bool> {
    let found = table.schema().await?;
    let names = |schema: &Schema| -> Vec<String> {
        schema
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect()
    };
    Ok(names(&found) == names(schema))
}

/// Why a save was not written.
enum SaveError {
    /// A table of the dataset's name, or the manifest, is not one this app writes.
    Foreign(String),
    /// Another save published first.
    Raced,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for SaveError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

impl From<spiral::Error> for SaveError {
    fn from(error: spiral::Error) -> Self {
        Self::Failed(error.into())
    }
}

/// Whether a save creates its dataset's table or writes the table's next version.
#[derive(Clone, Copy, Debug)]
enum Target {
    NewTable,
    NextVersion,
}

/// Write `picked`'s sessions as the next version of dataset `name` in `project`, with its
/// manifest row, in one commit, as `writer`, a client of the installation. Returns the version.
async fn write_version(
    writer: &Client,
    project: &str,
    sources: &Sources,
    request: &SaveRequest,
    picked: &Picked,
    created_by: &str,
) -> Result<Version, SaveError> {
    let head = main_head(writer, project).await?;
    let root = table_name(&request.name);
    let (target, mut write) = begin_write(writer, &head, project, &root).await?;
    for sessions in picked.ids.chunks(SESSIONS_PER_READ) {
        let rows = sources.rows(&request.filter, sessions).await?;
        for piece in record_batches(&rows, RECORD_BATCH_BYTES)? {
            write.append(piece).await?;
        }
    }
    let written = write.finish().await?;
    let version = Version {
        name: request.name.clone(),
        version: written.identity().version_id.simple().to_string(),
        sessions: i64::try_from(picked.ids.len()).map_err(anyhow::Error::from)?,
        matched: i64::try_from(picked.matched).map_err(anyhow::Error::from)?,
        created_by: created_by.to_owned(),
        created_at_ns: chrono::Utc::now()
            .timestamp_nanos_opt()
            .ok_or_else(|| anyhow!("the clock is out of range"))?,
        filter: serde_json::to_string(&request.filter).map_err(anyhow::Error::from)?,
    };
    let mut commit = head.commit().message(format!(
        "Save dataset {} ({} sessions)",
        request.name,
        picked.ids.len()
    ));
    match target {
        Target::NewTable => commit.create_table(&root, &written)?,
        Target::NextVersion => commit.update_table(&written)?,
    }
    stage_manifest_row(writer, &head, project, &mut commit, &version).await?;
    publish(commit).await?;
    Ok(version)
}

/// The write of dataset table `root`'s next version, which holds only the rows it appends, or of
/// a new table when the head binds none.
async fn begin_write(
    writer: &Client,
    head: &BranchHead,
    project: &str,
    root: &str,
) -> Result<(Target, TableWrite), SaveError> {
    if !has_table(head, root).await? {
        let write = writer
            .project(project)?
            .table_writer(dataset_schema())
            .await?;
        return Ok((Target::NewTable, write));
    }
    let table = head.table(root).await?;
    if !has_columns_of(&table, &dataset_schema()).await? {
        return Err(SaveError::Foreign(format!(
            "{root} has other columns than a dataset; save under another name."
        )));
    }
    let emptied = table.delete_rows(None).await?.table;
    Ok((Target::NextVersion, emptied.writer().await?))
}

/// Stage `version`'s row of the manifest in `commit`, creating the manifest on a Project's first
/// save.
async fn stage_manifest_row(
    writer: &Client,
    head: &BranchHead,
    project: &str,
    commit: &mut Commit,
    version: &Version,
) -> Result<(), SaveError> {
    let row = version.row()?;
    if !has_table(head, MANIFEST).await? {
        let created = writer.project(project)?.write_table(row).await?;
        commit.create_table(MANIFEST, &created)?;
        return Ok(());
    }
    let manifest = head.table(MANIFEST).await?;
    if !has_columns_of(&manifest, &manifest_schema()).await? {
        return Err(SaveError::Foreign(format!(
            "The Project's {MANIFEST} table is not Agents' record of datasets."
        )));
    }
    commit.update_table(&manifest.append(row).await?)?;
    Ok(())
}

/// Publish `commit`, sending it again while its outcome is unknown.
async fn publish(commit: Commit) -> Result<(), SaveError> {
    let mut sent = commit.publish().await;
    for _ in 0..PUBLISH_RESENDS {
        sent = match sent {
            Err(PublishError::Unknown { commit, message }) => {
                log!("publishing a dataset is sent again: {message}");
                commit.publish().await
            }
            done => done,
        };
    }
    match sent {
        Ok(_) => Ok(()),
        Err(PublishError::Conflict(_) | PublishError::BranchMoved { .. }) => Err(SaveError::Raced),
        Err(error) => Err(SaveError::Failed(anyhow!(error))),
    }
}

/// The installation's client for `project` in the viewer's Organization: it writes datasets.
async fn installation_client(
    state: &AppState,
    organization: &str,
    project: &str,
) -> Result<Client, ApiError> {
    let found = async {
        let installation = state
            .tenants
            .installation(&state.config, organization)
            .await?;
        anyhow::Ok(installation.project(project)?.client().clone())
    };
    found.await.map_err(|error| {
        log!("opening {project} as the installation failed: {error:#}");
        ApiError::new(
            502,
            "Agents could not reach this Project to write. Can its installation reach it?",
        )
    })
}

/// The tenant `scope` names, or a 404 for the demo, which keeps no datasets.
fn tenant(scope: &ProjectScope) -> Result<&str, ApiError> {
    if scope.is_demo {
        Err(ApiError::new(404, "Not Found"))
    } else {
        Ok(&scope.id)
    }
}

/// `POST /api/projects/{project}/datasets`: save the sessions `filter` picks as the next version
/// of dataset `name`, `{"name": ..., "filter": {...}}`. Answers the version once it is published.
pub async fn save(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let project = tenant(&scope)?;
    admit_change(&state, &headers, project).await?;
    let request: SaveRequest = serde_json::from_slice(&body)
        .map_err(|error| ApiError::unprocessable("body", "json_invalid", error.to_string()))?;
    if !is_dataset_name(&request.name) {
        return Err(ApiError::unprocessable(
            "name",
            "value_error",
            format!(
                "A name is a lowercase letter, then up to {} lowercase letters, digits and underscores.",
                MAX_NAME - 1
            ),
        ));
    }
    request.filter.validate()?;
    let caller = state.auth.caller(&headers)?;
    let sources = Sources::open(&state, &headers, project).await?;
    let (candidates, with_transcript) =
        tokio::try_join!(candidates(&sources.events, &request.filter), async {
            match &sources.transcript {
                Some(table) => transcript_sessions(table, &request.filter)
                    .await
                    .map_err(ApiError::internal),
                None => Ok(HashSet::new()),
            }
        },)?;
    let picked = pick(candidates, &with_transcript, &request.filter);
    if picked.ids.is_empty() {
        return Err(ApiError::new(422, "No session matches the filter."));
    }
    let writer = installation_client(&state, &caller.organization, project).await?;
    for attempt in 1..=SAVE_ATTEMPTS {
        match write_version(&writer, project, &sources, &request, &picked, &caller.user).await {
            Ok(version) => {
                return Ok(Json(json!({
                    "name": version.name,
                    "saved": version.json(),
                })));
            }
            Err(SaveError::Raced) if attempt < SAVE_ATTEMPTS => {
                log!("saving dataset {} of {project} starts again", request.name);
            }
            Err(SaveError::Raced) => {
                return Err(ApiError::new(
                    409,
                    "Other saves to this Project kept publishing first; save again.",
                ));
            }
            Err(SaveError::Foreign(detail)) => return Err(ApiError::new(409, detail)),
            Err(SaveError::Failed(error)) => return Err(ApiError::internal(format!("{error:#}"))),
        }
    }
    unreachable!("the last attempt returns")
}

/// Every version the manifest records, newest first, or a 404 when the viewer cannot read the
/// Project. A Project that never saved a dataset has none.
async fn read_versions(
    state: &AppState,
    headers: &HeaderMap,
    project: &str,
) -> Result<Vec<Version>, ApiError> {
    let manifest = match read_table(state, headers, project, MANIFEST).await {
        Ok(manifest) => manifest,
        Err(error) if error.status.as_u16() == 404 => {
            // A Project the viewer cannot read answers as a missing one.
            read_table(state, headers, project, LIVE).await?;
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    let read = async {
        let scan = manifest.scan(ScanOptions::default()).await?;
        versions_of(&read_all(scan).await?)
    };
    read.await.map_err(ApiError::internal)
}

/// The manifest's `rows` as versions, newest first.
fn versions_of(rows: &RecordBatch) -> Result<Vec<Version>> {
    let text = |name: &str| strings(column(rows, name)?.as_ref());
    let (names, versions, created_by, filters) = (
        text("name")?,
        text("version")?,
        text("created_by")?,
        text("filter")?,
    );
    let int = |name: &str| i64_values(column(rows, name)?.as_ref());
    let (sessions, matched, created_at) = (int("sessions")?, int("matched")?, int("created_at")?);
    let mut found: Vec<Version> = (0..rows.num_rows())
        .map(|i| Version {
            name: names.value(i).to_owned(),
            version: versions.value(i).to_owned(),
            sessions: sessions[i].unwrap_or(0),
            matched: matched[i].unwrap_or(0),
            created_by: created_by.value(i).to_owned(),
            created_at_ns: created_at[i].unwrap_or(0),
            filter: filters.value(i).to_owned(),
        })
        .collect();
    found.sort_by_key(|version| Reverse(version.created_at_ns));
    Ok(found)
}

/// `GET /api/projects/{project}/datasets`: each dataset, newest saved first, with its newest
/// version and how many it has, and the most sessions a dataset keeps.
pub async fn list(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let project = tenant(&scope)?;
    let versions = read_versions(&state, &headers, project).await?;
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for version in &versions {
        *counts.entry(&version.name).or_default() += 1;
    }
    let mut listed = HashSet::new();
    let datasets: Vec<Value> = versions
        .iter()
        .filter(|version| listed.insert(version.name.as_str()))
        .map(|latest| {
            json!({
                "name": latest.name,
                "versions": counts[latest.name.as_str()],
                "latest": latest.json(),
            })
        })
        .collect();
    Ok(Json(
        json!({ "datasets": datasets, "maxSessions": MAX_SESSIONS }),
    ))
}

/// `GET /api/projects/{project}/datasets/{name}`: every version of dataset `name`, newest first.
pub async fn dataset(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Path((_, name)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let project = tenant(&scope)?;
    let versions: Vec<Value> = read_versions(&state, &headers, project)
        .await?
        .iter()
        .filter(|version| version.name == name)
        .map(Version::json)
        .collect();
    if versions.is_empty() {
        return Err(ApiError::new(404, "Not Found"));
    }
    Ok(Json(json!({
        "name": name,
        "versions": versions,
    })))
}

#[cfg(test)]
mod tests {
    use arrow_array::cast::AsArray;
    use reqwest_middleware::reqwest::Url;
    use spiral::scandal::ScandalConfig;
    use spiral::{TableRoot, TableWrite};

    use super::*;

    fn filter() -> Filter {
        Filter {
            from_ms: 0,
            to_ms: 1,
            agent: None,
            person: None,
            repo: None,
            has_failures: None,
            has_full_transcript: None,
        }
    }

    fn candidate(id: &str, last_seen: i64, failures: i64) -> Candidate {
        Candidate {
            id: id.to_owned(),
            last_seen,
            failures,
        }
    }

    fn text(values: &[Option<&str>]) -> ArrayRef {
        Arc::new(StringArray::from(values.to_vec()))
    }

    fn times(values: &[Option<i64>]) -> ArrayRef {
        Arc::new(TimestampNanosecondArray::from(values.to_vec()))
    }

    fn batch(columns: Vec<(&str, ArrayRef)>) -> RecordBatch {
        RecordBatch::try_from_iter(columns).unwrap()
    }

    /// Two sessions' events, interleaved and out of order; `cost_usd` and most other columns
    /// are missing, as in a Project whose table predates them.
    fn events() -> RecordBatch {
        batch(vec![
            (
                "root_session_id",
                text(&[Some("b"), Some("a"), Some("a"), Some("a")]),
            ),
            (
                "observed_time",
                times(&[Some(5), Some(9), Some(9), Some(1)]),
            ),
            ("event_time", times(&[None, Some(3), Some(2), Some(1)])),
            (
                "sequence",
                Arc::new(Int64Array::from(vec![None, Some(1), Some(0), None])),
            ),
            (
                "tool_name",
                text(&[Some("b1"), Some("a3"), Some("a2"), Some("a1")]),
            ),
        ])
    }

    /// Session `a`'s transcript, with a message stored twice and an image stored twice.
    fn messages() -> RecordBatch {
        batch(vec![
            ("session_id", text(&[Some("a"), Some("a"), Some("a")])),
            ("message_uuid", text(&[Some("m2"), Some("m1"), Some("m2")])),
            ("timestamp", times(&[Some(2), Some(1), Some(2)])),
            (
                "role",
                text(&[Some("assistant"), Some("user"), Some("assistant")]),
            ),
            ("content", text(&[Some("[]"), Some("[]"), Some("[]")])),
        ])
    }

    fn images() -> RecordBatch {
        batch(vec![
            ("session_id", text(&[Some("a"), Some("a")])),
            ("message_uuid", text(&[Some("m1"), Some("m1")])),
            ("digest", text(&[Some("d1"), Some("d1")])),
            ("media_type", text(&[Some("image/png"), Some("image/png")])),
            ("size", Arc::new(Int64Array::from(vec![3, 3]))),
        ])
    }

    /// The values of struct field `field` in row `row` of list column `list`.
    fn listed(rows: &RecordBatch, list: &str, row: usize, field: &str) -> Vec<Option<String>> {
        let lists = rows.column_by_name(list).unwrap().as_list::<i32>();
        let items = lists.value(row);
        let values = strings(items.as_struct().column_by_name(field).unwrap().as_ref()).unwrap();
        values.iter().map(|v| v.map(str::to_owned)).collect()
    }

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn a_pick_keeps_matching_sessions_most_recent_first_up_to_the_cap() {
        let with_transcript = HashSet::from(["b".to_owned()]);
        let all = || {
            vec![
                candidate("a", 1, 2),
                candidate("b", 3, 0),
                candidate("c", 2, 0),
            ]
        };
        let picked = |filter: Filter| pick(all(), &with_transcript, &filter).ids;
        assert_eq!(picked(filter()), ids(&["b", "c", "a"]));
        let failing = Filter {
            has_failures: Some(true),
            ..filter()
        };
        assert_eq!(picked(failing), ids(&["a"]));
        let clean_without_transcript = Filter {
            has_failures: Some(false),
            has_full_transcript: Some(false),
            ..filter()
        };
        assert_eq!(picked(clean_without_transcript), ids(&["c"]));

        let many: Vec<Candidate> = (0..MAX_SESSIONS + 5)
            .map(|i| candidate(&format!("s{i}"), i as i64, 0))
            .collect();
        let capped = pick(many, &HashSet::new(), &filter());
        assert_eq!(capped.matched, MAX_SESSIONS + 5);
        assert_eq!(capped.ids.len(), MAX_SESSIONS);
        assert_eq!(capped.ids[0], format!("s{}", MAX_SESSIONS + 4));
    }

    #[test]
    fn each_session_is_a_row_of_its_ordered_trajectory() {
        let rows = shape(
            &ids(&["a", "b", "c"]),
            &events(),
            Some(&messages()),
            Some(&images()),
        )
        .unwrap();
        assert_eq!(rows.schema(), dataset_schema());
        let some = |values: &[&str]| -> Vec<Option<String>> {
            values.iter().map(|v| Some((*v).to_owned())).collect()
        };
        assert_eq!(
            listed(&rows, "events", 0, "tool_name"),
            some(&["a1", "a2", "a3"])
        );
        assert_eq!(listed(&rows, "events", 1, "tool_name"), some(&["b1"]));
        assert_eq!(listed(&rows, "events", 2, "tool_name"), Vec::new());
        assert_eq!(
            listed(&rows, "messages", 0, "message_uuid"),
            some(&["m1", "m2"])
        );
        assert_eq!(listed(&rows, "messages", 1, "message_uuid"), Vec::new());
        assert_eq!(listed(&rows, "attachments", 0, "digest"), some(&["d1"]));
        let first_events = rows
            .column_by_name("events")
            .unwrap()
            .as_list::<i32>()
            .value(0);
        assert_eq!(
            first_events
                .as_struct()
                .column_by_name("cost_usd")
                .unwrap()
                .null_count(),
            3
        );
    }

    #[test]
    fn a_project_without_transcripts_gives_empty_lists() {
        let rows = shape(&ids(&["a"]), &events(), None, None).unwrap();
        assert_eq!(listed(&rows, "messages", 0, "message_uuid"), Vec::new());
        assert_eq!(listed(&rows, "attachments", 0, "digest"), Vec::new());
    }

    #[test]
    fn filters_name_only_known_fields() {
        let parsed: Filter = serde_json::from_value(json!({
            "fromMs": 0, "toMs": 1, "repo": "spiraldb/agents", "hasFailures": false,
        }))
        .unwrap();
        assert_eq!(parsed.has_failures, Some(false));
        assert_eq!(parsed.has_full_transcript, None);
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            json!({"fromMs": 0, "toMs": 1, "repo": "spiraldb/agents", "hasFailures": false})
        );
        let unknown = json!({"fromMs": 0, "toMs": 1, "outcome": "success"});
        assert!(serde_json::from_value::<Filter>(unknown).is_err());
        assert!(
            Filter {
                from_ms: 1,
                ..filter()
            }
            .validate()
            .is_err()
        );
        assert!(
            Filter {
                person: Some(String::new()),
                ..filter()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn dataset_names_need_no_quoting() {
        assert!(is_dataset_name("hard_evals_2"));
        assert!(!is_dataset_name("2_evals"));
        assert!(!is_dataset_name("Evals"));
        assert!(!is_dataset_name("evals-hard"));
        assert!(!is_dataset_name(""));
        assert!(!is_dataset_name(&"a".repeat(MAX_NAME + 1)));
    }

    #[test]
    fn manifest_rows_read_back_newest_first() {
        let version = |name: &str, at: i64| Version {
            name: name.to_owned(),
            version: format!("{at:032x}"),
            sessions: 2,
            matched: 3,
            created_by: "user".to_owned(),
            created_at_ns: at,
            filter: serde_json::to_string(&filter()).unwrap(),
        };
        let rows = arrow_select::concat::concat_batches(
            &manifest_schema(),
            &[
                version("a", 1).row().unwrap(),
                version("b", 2).row().unwrap(),
            ],
        )
        .unwrap();
        let read = versions_of(&rows).unwrap();
        assert_eq!(read[0].name, "b");
        assert_eq!(read[1].json()["filter"], json!({"fromMs": 0, "toMs": 1}));
    }

    /// Arbor stores a dataset's nested lists as they were shaped: written to a local directory
    /// through the embedded runtime, which needs no stack.
    #[tokio::test]
    async fn a_dataset_reads_back_as_written() {
        let directory =
            std::env::temp_dir().join(format!("agents-dataset-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let root = TableRoot::directory(&Url::from_directory_path(&directory).unwrap()).unwrap();
        let client = Client::builder()
            .api_url("http://control-plane.invalid/")
            .embedded_scandal(ScandalConfig {
                local_files: true,
                ..ScandalConfig::default()
            })
            .build()
            .unwrap();
        let rows = shape(
            &ids(&["a", "b"]),
            &events(),
            Some(&messages()),
            Some(&images()),
        )
        .unwrap();
        let mut write = TableWrite::create_at(&client, &root, dataset_schema()).unwrap();
        write.append(rows).await.unwrap();
        let table = write.finish().await.unwrap();
        let scan = table.scan(ScanOptions::default()).await.unwrap();
        let read = read_all(scan).await.unwrap();

        // A later save's version holds only its own selection.
        let emptied = table.delete_rows(None).await.unwrap().table;
        let mut next = emptied.writer().await.unwrap();
        next.append(shape(&ids(&["c"]), &events(), None, None).unwrap())
            .await
            .unwrap();
        let next = next.finish().await.unwrap();
        let replaced = read_all(next.scan(ScanOptions::default()).await.unwrap())
            .await
            .unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        assert_eq!(
            strings(column(&replaced, "session_id").unwrap().as_ref())
                .unwrap()
                .iter()
                .collect::<Vec<_>>(),
            vec![Some("c")]
        );
        assert_eq!(read.num_rows(), 2);
        assert_eq!(
            listed(&read, "events", 0, "tool_name"),
            [Some("a1"), Some("a2"), Some("a3")]
                .map(|v| v.map(str::to_owned))
                .to_vec()
        );
        assert_eq!(
            listed(&read, "attachments", 0, "digest"),
            vec![Some("d1".to_owned())]
        );
    }
}
