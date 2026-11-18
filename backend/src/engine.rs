//! The replay: SWE-chat as a live, never-ending stream of coding-agent traces.
//!
//! The replay reads the timed rows of `observations_by_arrival` in order, pass after pass, and
//! only ever adds rows. Each pass replays every source session again as a new session: its IDs
//! get a `~r<pass>` suffix, and the `replay_pass` and `source_session_id` columns name the pass
//! and the original session. `observations_live` therefore holds each conversation once per pass.
//!
//! Every timestamp is moved to the moment the replay emits the row: sessions start at a steady
//! rate, in their original order, and each plays at its original pace for its first minutes, then
//! keeps up with the replay. `observed_time` is when the row arrives. Every interval, the rows due
//! by then form one batch, which the replayer ingests into `observations_live` as one segment.
//!
//! A batch's state (the schedule, the end of the emitted rows and where reading resumes) is what
//! a restart resumes from. The schedule is piecewise: a change of rate or pace starts a new
//! segment at the position the replay has reached, so every row it placed before keeps its time,
//! and a restart recomputes exactly which rows it already emitted.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use arrow_array::{
    Array, ArrayRef, Int64Array, RecordBatch, StringArray, TimestampNanosecondArray, UInt32Array,
};
use arrow_ord::sort::{SortColumn, lexsort_to_indices, sort_to_indices};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use arrow_select::concat::concat_batches;
use arrow_select::take::take_record_batch;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use spiral::{Client, ScanOptions, Table};

use crate::arrow_util::{batch_bytes, column, i64_values, read_all, row_ids, strings, without};
use crate::gaps::{GapClock, MAX_GAP_NS};
use crate::platform::{BRANCH, SOURCE, WINDOWS};
use crate::schedule::{Schedule, Segment, search_right};
use crate::subagents::{Children, Spawns, as_child_sessions};

pub const VIRTUAL_ROW: &str = "_virtual_row";
const SOURCE_ROW: &str = "_source_row";
/// Columns that identify a session's rows; each pass gives them new values.
const ID_COLUMNS: [&str; 7] = [
    "id",
    "trace_id",
    "span_id",
    "parent_span_id",
    "session_id",
    "parent_session_id",
    "correlation_id",
];
const TIME_COLUMNS: [&str; 4] = [
    "start_time",
    "end_time",
    "completion_start_time",
    "observed_time",
];
/// Token counts SWE-chat keeps in `attributes`, copied into the typed columns that readers sum.
const TOKEN_COLUMNS: [&str; 2] = ["input_tokens", "output_tokens"];
/// Rounding can place a row that is not read yet up to a few nanoseconds before its reach time.
const DUE_MARGIN_NS: i64 = 1_000_000;
/// Source rows the reader scans at once, for the two columns that schedule them.
const CHUNK_ROWS: u64 = 50_000;
/// The source columns that say when a row is due: its original time and its session.
const SCHEDULE_COLUMNS: [&str; 2] = ["observed_time", "session_id"];
/// What the replay assumes a row takes before it has emitted one, to size the first batch.
const ROW_BYTES_GUESS: usize = 8 << 10;

/// The replay's state after a batch: what a restart resumes from. It is stored as JSON in
/// `replayer_batches.state`, in the format the Python replayer wrote.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplayState {
    pub batch_seq: i64,
    pub taken_at: i64,
    pub segments: Vec<Segment>,
    pub emitted_before: i64,
    pub resume_virtual_row: i64,
    pub replay_pass: i64,
    pub source_time: Option<i64>,
    /// How long a replayed session lasts on average with its pauses capped. The app turns a number
    /// of sessions replaying at once into a rate of starting them with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ns: Option<i64>,
    /// How far folds had reached when the batch was taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fold: Option<FoldStatus>,
}

/// How far folds have reached: the newest batch in `observations_live`, and the batches ingested
/// after it, which wait for a fold.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FoldStatus {
    pub batch: Option<i64>,
    pub waiting: i64,
    /// How long the oldest waiting batch has waited.
    pub lag_ms: i64,
    pub measured_at_ms: i64,
}

/// Where the last batch's time went, and how many rows wait for later batches.
#[derive(Clone, Copy, Debug, Default)]
pub struct BatchTimings {
    /// Reading the schedule columns of the rows the reader reached.
    pub reach: Duration,
    /// Reading the batch's rows from the source by row ID.
    pub read: Duration,
    /// Replaying them into the live table's rows.
    pub shape: Duration,
    pub bytes: usize,
    pub waiting: usize,
}

pub fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or_default()
}

/// The original observed time of source row `row`, or None when it has none.
async fn source_time(source: &Table, row: u64) -> Result<Option<i64>> {
    let scan = source
        .scan(ScanOptions {
            columns: Some(vec!["observed_time".to_owned()]),
            row_ids: row_ids(row..row + 1),
            ..ScanOptions::default()
        })
        .await?;
    let rows = read_all(scan).await?;
    let values = i64_values(column(&rows, "observed_time")?.as_ref())?;
    Ok(values.first().copied().flatten())
}

/// The first source row whose original time is at or after `at_ns`; untimed rows sort last.
async fn first_row_at(source: &Table, total: u64, at_ns: i64) -> Result<u64> {
    let (mut low, mut high) = (0, total);
    while low < high {
        let mid = (low + high) / 2;
        match source_time(source, mid).await? {
            Some(time) if time < at_ns => low = mid + 1,
            _ => high = mid,
        }
    }
    Ok(low)
}

/// Each timed source session's first original time.
async fn session_starts(windows: &Table) -> Result<HashMap<String, i64>> {
    let scan = windows
        .scan(ScanOptions {
            columns: Some(vec![
                "session_id".to_owned(),
                "first_observed_time".to_owned(),
            ]),
            ..ScanOptions::default()
        })
        .await?;
    let rows = read_all(scan).await?;
    let sessions = strings(column(&rows, "session_id")?.as_ref())?;
    let firsts = i64_values(column(&rows, "first_observed_time")?.as_ref())?;
    Ok(sessions
        .iter()
        .zip(firsts)
        .filter_map(|(session, first)| Some((session?.to_owned(), first?)))
        .collect())
}

/// Reads the source's timed rows in order, pass after pass, for the columns that schedule them.
/// Virtual row `(pass - 1) * rows + row` is source row `row` in pass `pass`.
struct SourceReader {
    source: Table,
    rows: u64,
    schedule: Schedule,
    buffer: Option<RecordBatch>,
    buffer_start: u64,
    /// Original observed times of the buffer's rows.
    originals: Vec<i64>,
    /// Where the schedule reaches each of them.
    positions: Vec<f64>,
    pos: usize,
    /// Original time of the last row taken.
    read_through: Option<i64>,
}

/// Source rows the reader took: their pass, the virtual row of the first, and their schedule
/// columns.
struct Taken {
    replay_pass: i64,
    first_virtual_row: i64,
    rows: RecordBatch,
}

impl SourceReader {
    fn new(source: Table, rows: u64, schedule: Schedule, start: u64) -> Self {
        Self {
            source,
            rows,
            schedule,
            buffer: None,
            buffer_start: start,
            originals: Vec::new(),
            positions: Vec::new(),
            pos: 0,
            read_through: None,
        }
    }

    fn next_virtual_row(&self) -> u64 {
        self.buffer_start + self.pos as u64
    }

    fn replay_pass(&self) -> i64 {
        (self.next_virtual_row() / self.rows + 1) as i64
    }

    fn buffered(&self) -> usize {
        self.buffer.as_ref().map_or(0, RecordBatch::num_rows)
    }

    async fn refill(&mut self) -> Result<()> {
        let start = self.next_virtual_row();
        let (passes, row) = (start / self.rows, start % self.rows);
        let end = self.rows.min(row + CHUNK_ROWS);
        let scan = self
            .source
            .scan(ScanOptions {
                columns: Some(SCHEDULE_COLUMNS.map(str::to_owned).to_vec()),
                row_ids: row_ids(row..end),
                row_id_column: Some(SOURCE_ROW.to_owned()),
                ..ScanOptions::default()
            })
            .await?;
        let rows = read_all(scan).await?;
        if rows.num_rows() as u64 != end - row {
            bail!(
                "{SOURCE} returned {} rows for row IDs {row}..{end}",
                rows.num_rows()
            );
        }
        let order = sort_to_indices(column(&rows, SOURCE_ROW)?, None, None)?;
        let rows = without(&take_record_batch(&rows, &order)?, SOURCE_ROW)?;
        self.originals = i64_values(column(&rows, "observed_time")?.as_ref())?
            .into_iter()
            .map(|time| time.ok_or_else(|| anyhow!("a timed source row has no observed_time")))
            .collect::<Result<_>>()?;
        let replay_pass = passes as i64 + 1;
        self.positions = self
            .originals
            .iter()
            .map(|original| self.schedule.position(*original, replay_pass))
            .collect();
        self.buffer = Some(rows);
        self.buffer_start = start;
        self.pos = 0;
        Ok(())
    }

    /// The rows the schedule reaches by `position`, by pass.
    async fn take_until(&mut self, position: f64) -> Result<Vec<Taken>> {
        let mut taken = Vec::new();
        loop {
            if self.pos >= self.buffered() {
                self.refill().await?;
            }
            let rest = &self.positions[self.pos..];
            let count = search_right(rest.len(), |i| rest[i], position);
            if count == 0 {
                return Ok(taken);
            }
            let first = self.next_virtual_row();
            let buffer = self.buffer.as_ref().expect("a refilled buffer");
            taken.push(Taken {
                replay_pass: (first / self.rows + 1) as i64,
                first_virtual_row: first as i64,
                rows: buffer.slice(self.pos, count),
            });
            self.pos += count;
            self.read_through = Some(self.originals[self.pos - 1]);
            if self.pos < self.buffered() {
                return Ok(taken);
            }
        }
    }
}

/// Each row's original observed time and its session's original start. A row of a session
/// without a window starts its own; no session starts after its rows.
fn session_starts_of(
    rows: &RecordBatch,
    starts: &HashMap<String, i64>,
) -> Result<(Vec<i64>, Vec<i64>)> {
    let observed: Vec<i64> = i64_values(column(rows, "observed_time")?.as_ref())?
        .into_iter()
        .map(|time| time.ok_or_else(|| anyhow!("a timed source row has no observed_time")))
        .collect::<Result<_>>()?;
    let sessions = strings(column(rows, "session_id")?.as_ref())?;
    let session_start = (0..rows.num_rows())
        .map(|i| {
            let start = sessions
                .is_valid(i)
                .then(|| starts.get(sessions.value(i)).copied())
                .flatten()
                .unwrap_or(observed[i]);
            start.min(observed[i])
        })
        .collect();
    Ok((observed, session_start))
}

/// When the rows of `rows`, in `replay_pass`, arrive: their placed `observed_time`.
fn arrival_times(
    rows: &RecordBatch,
    replay_pass: i64,
    starts: &HashMap<String, i64>,
    clock: &GapClock,
    schedule: &Schedule,
) -> Result<Vec<i64>> {
    let (observed, session_start) = session_starts_of(rows, starts)?;
    let sessions = strings(column(rows, "session_id")?.as_ref())?;
    Ok((0..rows.num_rows())
        .map(|i| {
            let capped = capped_since(clock, &sessions, i, observed[i]);
            schedule.place(observed[i], session_start[i], replay_pass, capped)
        })
        .collect())
}

/// The capped time from the session of row `i` to `original` (see `gaps`).
fn capped_since(clock: &GapClock, sessions: &StringArray, i: usize, original: i64) -> Option<i64> {
    sessions
        .is_valid(i)
        .then(|| clock.since_start(sessions.value(i), original))
        .flatten()
}

/// Source rows as this pass replays them: new IDs, lineage columns, and timestamps on the
/// replay schedule, plus the `_virtual_row` of each, which orders them and resumes the replay.
fn replay_rows(
    rows: &RecordBatch,
    replay_pass: i64,
    virtual_rows: &[i64],
    starts: &HashMap<String, i64>,
    clock: &GapClock,
    schedule: &Schedule,
) -> Result<RecordBatch> {
    let count = rows.num_rows();
    let (_, session_start) = session_starts_of(rows, starts)?;
    let sessions = strings(column(rows, "session_id")?.as_ref())?;

    let mut replaced: HashMap<&str, ArrayRef> = HashMap::new();
    let mut placed_times: HashMap<&str, Vec<Option<i64>>> = HashMap::new();
    for name in TIME_COLUMNS {
        let source = column(rows, name)?;
        let timezone = match source.data_type() {
            DataType::Timestamp(TimeUnit::Nanosecond, timezone) => timezone.clone(),
            other => bail!("{name} is {other}, not a nanosecond timestamp"),
        };
        let placed: Vec<Option<i64>> = i64_values(source.as_ref())?
            .into_iter()
            .enumerate()
            .map(|(i, original)| {
                original.map(|original| {
                    let capped = capped_since(clock, &sessions, i, original);
                    schedule.place(original, session_start[i], replay_pass, capped)
                })
            })
            .collect();
        replaced.insert(
            name,
            Arc::new(TimestampNanosecondArray::from(placed.clone()).with_timezone_opt(timezone)),
        );
        placed_times.insert(name, placed);
    }
    let original_durations = i64_values(column(rows, "duration_ns")?.as_ref())?;
    let durations: Int64Array = (0..count)
        .map(
            |i| match (placed_times["start_time"][i], placed_times["end_time"][i]) {
                (Some(start), Some(end)) => Some(end.wrapping_sub(start)),
                _ => original_durations[i],
            },
        )
        .collect();
    replaced.insert(
        "duration_ns",
        arrow_cast::cast(&durations, column(rows, "duration_ns")?.data_type())?,
    );
    let suffix = format!("~r{replay_pass}");
    for name in ID_COLUMNS {
        let ids = strings(column(rows, name)?.as_ref())?;
        let suffixed: StringArray = ids
            .iter()
            .map(|id| id.map(|id| format!("{id}{suffix}")))
            .collect();
        replaced.insert(
            name,
            arrow_cast::cast(&suffixed, column(rows, name)?.data_type())?,
        );
    }

    let schema = rows.schema();
    let mut fields: Vec<Field> = schema.fields().iter().map(|f| f.as_ref().clone()).collect();
    let mut columns: Vec<ArrayRef> = schema
        .fields()
        .iter()
        .zip(rows.columns())
        .map(|(field, values)| {
            replaced
                .get(field.name().as_str())
                .cloned()
                .unwrap_or_else(|| Arc::clone(values))
        })
        .collect();
    fields.push(Field::new("replay_pass", DataType::Int64, false));
    columns.push(Arc::new(Int64Array::from(vec![replay_pass; count])));
    fields.push(Field::new("source_session_id", DataType::Utf8, true));
    columns.push(Arc::new(sessions));
    fields.push(Field::new(VIRTUAL_ROW, DataType::Int64, false));
    columns.push(Arc::new(Int64Array::from(virtual_rows.to_vec())));
    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns,
    )?)
}

/// A batch's rows as `observations_live` stores them.
///
/// Subagents' messages move to the subagents' own sessions (see `subagents`). Readers sum, filter
/// and list values that SWE-chat keeps in JSON text, so they are copied into plain columns here:
/// token counts into the typed columns where those are null, and the repo, the user's prompt and
/// the AI title into `repo_id`, `prompt_text` and `ai_title`. A subagent's title is the
/// description of the `Task` call that started it. The JSON columns stay as they are.
fn live_rows(rows: &RecordBatch, batch_seq: i64, spawns: &Spawns) -> Result<RecordBatch> {
    let Children {
        rows,
        titles: subagent_titles,
    } = as_child_sessions(&without(rows, VIRTUAL_ROW)?, spawns)?;
    let count = rows.num_rows();
    let attributes: Vec<Map<String, Value>> = strings(column(&rows, "attributes")?.as_ref())?
        .iter()
        .map(json_object)
        .collect();
    let mut replaced: HashMap<&str, ArrayRef> = HashMap::new();
    for name in TOKEN_COLUMNS {
        let values = i64_values(column(&rows, name)?.as_ref())?;
        let filled: Int64Array = values
            .into_iter()
            .zip(&attributes)
            .map(|(value, attributes)| value.or_else(|| count_of(attributes.get(name))))
            .collect();
        replaced.insert(
            name,
            arrow_cast::cast(&filled, column(&rows, name)?.data_type())?,
        );
    }
    let names = strings(column(&rows, "name")?.as_ref())?;
    let inputs = strings(column(&rows, "input")?.as_ref())?;
    let outputs = strings(column(&rows, "output")?.as_ref())?;
    let repo_ids: StringArray = attributes
        .iter()
        .map(|attributes| text(attributes.get("repo_id")))
        .collect();
    let prompts: StringArray = (0..count)
        .map(|i| {
            (names.is_valid(i) && names.value(i) == "user_prompt")
                .then(|| content(inputs.is_valid(i).then(|| inputs.value(i))))
                .flatten()
        })
        .collect();
    let titles: StringArray = (0..count)
        .map(|i| {
            (names.is_valid(i) && names.value(i) == "ai_title")
                .then(|| {
                    let title = content(outputs.is_valid(i).then(|| outputs.value(i)));
                    text(json_object(title.as_deref()).get("aiTitle"))
                })
                .flatten()
                .or_else(|| subagent_titles[i].clone())
        })
        .collect();

    let schema = rows.schema();
    let mut fields: Vec<Field> = schema.fields().iter().map(|f| f.as_ref().clone()).collect();
    let mut columns: Vec<ArrayRef> = schema
        .fields()
        .iter()
        .zip(rows.columns())
        .map(|(field, values)| {
            replaced
                .get(field.name().as_str())
                .cloned()
                .unwrap_or_else(|| Arc::clone(values))
        })
        .collect();
    fields.push(Field::new("batch_seq", DataType::Int64, false));
    columns.push(Arc::new(Int64Array::from(vec![batch_seq; count])));
    for (name, values) in [
        ("repo_id", repo_ids),
        ("prompt_text", prompts),
        ("ai_title", titles),
    ] {
        fields.push(Field::new(name, DataType::Utf8, true));
        columns.push(Arc::new(values));
    }
    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns,
    )?)
}

/// A JSON object from text, or an empty one when the text is missing, invalid or not an object.
pub(crate) fn json_object(text: Option<&str>) -> Map<String, Value> {
    match text
        .filter(|text| !text.is_empty())
        .map(serde_json::from_str)
    {
        Some(Ok(Value::Object(object))) => object,
        _ => Map::new(),
    }
}

/// A nonempty string value.
pub(crate) fn text(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

/// The `content` string of a JSON payload.
pub(crate) fn content(payload: Option<&str>) -> Option<String> {
    text(json_object(payload).get("content"))
}

/// A token count as Python's `int()` reads it from a JSON value: integers, truncated floats,
/// booleans and integer strings.
fn count_of(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|f| f.is_finite() && f.abs() < 9.2e18)
                .map(|f| f.trunc() as i64)
        }),
        Value::String(text) => python_int(text),
        _ => None,
    }
}

/// `int(text)` for a base-10 string: surrounding whitespace, a sign, and underscores between
/// digits.
fn python_int(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, digits) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    let value: i64 = digits.replace('_', "").parse().ok()?;
    Some(if negative { -value } else { value })
}

/// How much wall time a bucket of waiting rows spans. A batch takes whole buckets, so a bucket
/// must fit in one segment at any rate: at 100,000 sessions at once, a quarter second of rows is
/// about 40 MB.
const BUCKET_NS: i64 = 250_000_000;
/// The most a batch may hold: ScanDAL takes at most 128 MiB in one segment.
const SEGMENT_BYTES: usize = 100 << 20;

/// Rows read but not yet emitted, bucketed by the `bucket_ns` of wall time they arrive in, as
/// their virtual rows. A row can wait for most of its session, so the replay keeps only where it
/// is and reads its columns once its bucket is due: at a high rate, the rows waiting would not fit
/// in memory.
///
/// A bucket is emitted whole once it has ended, so `emitted_before` is a single wall time: every
/// row that arrives before it has been emitted, and no row after it has.
struct Pending {
    bucket_ns: i64,
    emitted_before: i64,
    buckets: BTreeMap<i64, Vec<i64>>,
    waiting: usize,
}

/// Buckets taken for one batch, which can go back if their rows turn out too large for one.
struct Due {
    buckets: Vec<(i64, Vec<i64>)>,
    emitted_before: i64,
}

impl Due {
    fn rows(&self) -> Vec<i64> {
        self.buckets
            .iter()
            .flat_map(|(_, rows)| rows.iter().copied())
            .collect()
    }

    fn row_count(&self) -> usize {
        self.buckets.iter().map(|(_, rows)| rows.len()).sum()
    }
}

impl Pending {
    fn new(bucket_ns: i64, emitted_before: i64) -> Self {
        Self {
            bucket_ns,
            emitted_before,
            buckets: BTreeMap::new(),
            waiting: 0,
        }
    }

    /// Adds rows by their virtual rows and arrival times.
    fn add(&mut self, virtual_rows: &[i64], arrivals: &[i64]) {
        for (row, arrival) in virtual_rows.iter().zip(arrivals) {
            // Rows that arrive earlier were emitted before a restart.
            if *arrival >= self.emitted_before {
                self.buckets
                    .entry(arrival.div_euclid(self.bucket_ns))
                    .or_default()
                    .push(*row);
                self.waiting += 1;
            }
        }
    }

    /// The oldest buckets that have ended by `now_ns`, at least one and up to `max_rows` rows;
    /// None when no bucket has ended.
    fn take_due(&mut self, now_ns: i64, max_rows: usize) -> Option<Due> {
        let mut due = Due {
            buckets: Vec::new(),
            emitted_before: self.emitted_before,
        };
        let mut rows = 0;
        while let Some(entry) = self.buckets.first_entry() {
            let key = *entry.key();
            let ended = key.wrapping_add(1).wrapping_mul(self.bucket_ns) <= now_ns;
            if !ended || (rows > 0 && rows + entry.get().len() > max_rows) {
                break;
            }
            let bucket = entry.remove();
            rows += bucket.len();
            due.buckets.push((key, bucket));
            self.emitted_before = (key + 1) * self.bucket_ns;
        }
        self.waiting -= rows;
        (rows > 0).then_some(due)
    }

    /// Returns buckets `take_due` took and the batch did not emit.
    fn put_back(&mut self, due: Due) {
        self.emitted_before = due.emitted_before;
        for (key, rows) in due.buckets {
            self.waiting += rows.len();
            self.buckets.insert(key, rows);
        }
    }

    fn first_virtual_row(&self) -> Option<i64> {
        self.buckets.values().flatten().min().copied()
    }
}

/// The source rows behind `virtual_rows`, read by row ID, as their passes replay them, in arrival
/// order.
async fn replayed(
    source: &Table,
    timed_rows: u64,
    virtual_rows: &[i64],
    starts: &HashMap<String, i64>,
    clock: &GapClock,
    schedule: &Schedule,
) -> Result<RecordBatch> {
    let source_row = |row: i64| row as u64 % timed_rows;
    let mut wanted: Vec<u64> = virtual_rows.iter().map(|row| source_row(*row)).collect();
    wanted.sort_unstable();
    wanted.dedup();
    let mut ranges: Vec<Range<u64>> = Vec::new();
    for row in &wanted {
        match ranges.last_mut() {
            Some(range) if range.end == *row => range.end += 1,
            _ => ranges.push(*row..*row + 1),
        }
    }
    let scan = source
        .scan(ScanOptions {
            row_ids: Some(ranges),
            row_id_column: Some(SOURCE_ROW.to_owned()),
            ..ScanOptions::default()
        })
        .await?;
    let rows = read_all(scan).await?;
    let ids = i64_values(column(&rows, SOURCE_ROW)?.as_ref())?;
    if rows.num_rows() != wanted.len() {
        bail!(
            "{SOURCE} returned {} of {} rows",
            rows.num_rows(),
            wanted.len()
        );
    }
    let index: HashMap<u64, u32> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.unwrap_or(-1) as u64, i as u32))
        .collect();
    let rows = without(&rows, SOURCE_ROW)?;
    let mut by_pass: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for row in virtual_rows {
        by_pass
            .entry(*row / timed_rows as i64 + 1)
            .or_default()
            .push(*row);
    }
    let mut parts = Vec::with_capacity(by_pass.len());
    for (pass, pass_rows) in by_pass {
        let indices = pass_rows
            .iter()
            .map(|row| {
                index
                    .get(&source_row(*row))
                    .copied()
                    .ok_or_else(|| anyhow!("{SOURCE} did not return row {}", source_row(*row)))
            })
            .collect::<Result<Vec<u32>>>()?;
        let part = take_record_batch(&rows, &UInt32Array::from(indices))?;
        parts.push(replay_rows(
            &part, pass, &pass_rows, starts, clock, schedule,
        )?);
    }
    let batch = concat_batches(&parts[0].schema(), &parts)?;
    let order = lexsort_to_indices(
        &[
            SortColumn {
                values: Arc::clone(column(&batch, "observed_time")?),
                options: None,
            },
            SortColumn {
                values: Arc::clone(column(&batch, VIRTUAL_ROW)?),
                options: None,
            },
        ],
        None,
    )?;
    Ok(take_record_batch(&batch, &order)?)
}

/// A started replay: the schedule, the reader and the rows waiting to be emitted.
struct Run {
    schedule: Schedule,
    reader: SourceReader,
    pending: Pending,
    batch_seq: i64,
}

/// The replay of the source into `observations_live`: which rows each batch holds.
///
/// `start` sets it up from a batch's state, or fresh; `take` returns the next due batch, as the
/// live table's rows, with the state after it.
pub struct Replay {
    source: Table,
    timed_rows: u64,
    starts: HashMap<String, i64>,
    clock: GapClock,
    spawns: Spawns,
    /// The bytes a replayed row has taken, on average in the last batch.
    row_bytes: usize,
    timings: BatchTimings,
    last_ns: i64,
    interval_ns: i64,
    backfill_ns: i64,
    run: Option<Run>,
}

impl Replay {
    pub async fn open(
        client: &Client,
        source_project: &str,
        interval_ns: i64,
        backfill_ns: i64,
    ) -> Result<Self> {
        let head = client.project(source_project)?.branch(BRANCH).await?;
        let source = head.table(SOURCE).await.context(SOURCE)?;
        let windows = head.table(WINDOWS).await.context(WINDOWS)?;
        let splits = source
            .scan(ScanOptions {
                columns: Some(vec!["observed_time".to_owned()]),
                ..ScanOptions::default()
            })
            .await?;
        let total: u64 = splits
            .splits()
            .iter()
            .map(|split| {
                split
                    .estimated_rows
                    .filter(|rows| *rows != 0)
                    .unwrap_or(split.rows.end - split.rows.start)
            })
            .sum();
        let timed_rows = first_row_at(&source, total, i64::MAX).await?;
        if timed_rows == 0 {
            bail!("{SOURCE} has no timed rows");
        }
        let starts = session_starts(&windows).await?;
        if starts.is_empty() {
            bail!("{WINDOWS} has no timed sessions");
        }
        let last_ns = source_time(&source, timed_rows - 1)
            .await?
            .ok_or_else(|| anyhow!("the last timed row of {SOURCE} has no time"))?;
        let spawns = Spawns::read(&source)
            .await
            .context("the Task calls of the source")?;
        let clock = GapClock::read(&source, timed_rows)
            .await
            .context("the event times of the source")?;
        Ok(Self {
            source,
            timed_rows,
            starts,
            clock,
            spawns,
            row_bytes: ROW_BYTES_GUESS,
            timings: BatchTimings::default(),
            last_ns,
            interval_ns,
            backfill_ns,
            run: None,
        })
    }

    /// Where the last batch's time went.
    pub fn timings(&self) -> BatchTimings {
        self.timings
    }

    /// Resume after `state`'s batch, or start fresh when it is None. `stopped` shifts the
    /// schedule by the time since that batch, as after a stop; otherwise the replay continues
    /// where it is. Either way a rate that differs, or the gap cap where the schedule had none,
    /// applies to sessions that start from now on.
    pub fn start(
        &mut self,
        state: Option<&ReplayState>,
        ns_per_session: f64,
        realtime_ns: i64,
        now_ns: i64,
        stopped: bool,
    ) {
        let starts: Vec<i64> = self.starts.values().copied().collect();
        let (schedule, batch_seq, start, emitted_before) = match state {
            None => {
                let segment = Segment {
                    position: 0.0,
                    wall: now_ns - self.backfill_ns,
                    ns_per_session,
                    realtime_ns,
                    max_gap_ns: Some(MAX_GAP_NS),
                };
                (Schedule::new(&starts, self.last_ns, vec![segment]), 0, 0, 0)
            }
            Some(state) => {
                let schedule = Schedule::new(&starts, self.last_ns, state.segments.clone());
                let shift = if stopped { now_ns - state.taken_at } else { 0 };
                let schedule = schedule.shifted(shift).changed(
                    now_ns,
                    ns_per_session,
                    realtime_ns,
                    Some(MAX_GAP_NS),
                );
                (
                    schedule,
                    state.batch_seq + 1,
                    state.resume_virtual_row,
                    state.emitted_before + shift,
                )
            }
        };
        self.run = Some(Run {
            reader: SourceReader::new(
                self.source.clone(),
                self.timed_rows,
                schedule.clone(),
                start as u64,
            ),
            schedule,
            pending: Pending::new(BUCKET_NS, emitted_before),
            batch_seq,
        });
    }

    /// The next due batch as `observations_live` rows, and the state after it.
    pub async fn take(
        &mut self,
        now_ns: i64,
        max_rows: usize,
        max_bytes: usize,
    ) -> Result<Option<(RecordBatch, ReplayState)>> {
        let run = self
            .run
            .as_mut()
            .ok_or_else(|| anyhow!("start the replay first"))?;
        // Every row due by `now_ns` is read first: an unread row arrives after `now_ns`.
        let started = Instant::now();
        let reach = run.schedule.position_at(now_ns);
        for taken in run.reader.take_until(reach).await? {
            let arrivals = arrival_times(
                &taken.rows,
                taken.replay_pass,
                &self.starts,
                &self.clock,
                &run.schedule,
            )?;
            let virtual_rows: Vec<i64> = (0..arrivals.len() as i64)
                .map(|i| taken.first_virtual_row + i)
                .collect();
            run.pending.add(&virtual_rows, &arrivals);
        }
        // Rows are read only now, so their size is known only after; the cap on rows follows the
        // size rows have had.
        let mut row_cap = max_rows.min(max_bytes / self.row_bytes.max(1)).max(1);
        // Buckets are short so that a batch can stop at the cap, but batches still come once an
        // interval: they take the buckets that ended by the last interval boundary.
        let due_by = (now_ns - DUE_MARGIN_NS).div_euclid(self.interval_ns) * self.interval_ns;
        let reached = Instant::now();
        // A batch of rows larger than the last batch's can overshoot a segment; then its later
        // buckets go back, for the next batch.
        let (batch, bytes) = loop {
            let Some(due) = run.pending.take_due(due_by, row_cap) else {
                return Ok(None);
            };
            let batch = replayed(
                &self.source,
                self.timed_rows,
                &due.rows(),
                &self.starts,
                &self.clock,
                &run.schedule,
            )
            .await?;
            let bytes = batch_bytes(&batch);
            if bytes <= SEGMENT_BYTES || due.buckets.len() == 1 {
                break (batch, bytes);
            }
            row_cap = (due.row_count() / 2).max(1);
            run.pending.put_back(due);
        };
        let read = Instant::now();
        self.row_bytes = bytes / batch.num_rows().max(1);
        let rows = live_rows(&batch, run.batch_seq, &self.spawns)?;
        self.timings = BatchTimings {
            reach: reached - started,
            read: read - reached,
            shape: read.elapsed(),
            bytes,
            waiting: run.pending.waiting,
        };
        let reader_row = run.reader.next_virtual_row() as i64;
        let state = ReplayState {
            batch_seq: run.batch_seq,
            taken_at: self::now_ns(),
            segments: run.schedule.segments().to_vec(),
            emitted_before: run.pending.emitted_before,
            resume_virtual_row: run
                .pending
                .first_virtual_row()
                .map_or(reader_row, |pending| pending.min(reader_row)),
            replay_pass: run.reader.replay_pass(),
            source_time: run.reader.read_through,
            session_ns: Some(self.clock.mean_session_ns()),
            fold: None,
        };
        run.batch_seq += 1;
        Ok(Some((rows, state)))
    }
}

#[cfg(test)]
mod tests {
    use arrow_array::cast::AsArray;
    use arrow_array::types::UInt64Type;
    use serde_json::json;

    use super::*;

    #[test]
    fn counts_read_like_python_int() {
        assert_eq!(count_of(Some(&json!(12))), Some(12));
        assert_eq!(count_of(Some(&json!(12.9))), Some(12));
        assert_eq!(count_of(Some(&json!(true))), Some(1));
        assert_eq!(count_of(Some(&json!(" 1_000 "))), Some(1000));
        assert_eq!(count_of(Some(&json!("-7"))), Some(-7));
        assert_eq!(count_of(Some(&json!("1.5"))), None);
        assert_eq!(count_of(Some(&json!(null))), None);
        assert_eq!(count_of(Some(&json!([1]))), None);
        assert_eq!(count_of(None), None);
    }

    #[test]
    fn extracts_titles_from_nested_json() {
        let output = r#"{"content": "{\"aiTitle\": \"Fix the build\"}"}"#;
        let title = content(Some(output));
        assert_eq!(
            text(json_object(title.as_deref()).get("aiTitle")),
            Some("Fix the build".to_owned())
        );
        assert_eq!(content(Some("not json")), None);
        assert_eq!(content(Some(r#"{"content": ""}"#)), None);
    }

    #[test]
    fn states_round_trip_the_python_format() {
        let stored = json!({
            "segments": [{"wall": 1794942307809595000_i64, "position": 0.0, "realtime_ns": 1800000000000_i64, "ns_per_session": 12000000000.0}],
            "taken_at": 1794944118135615000_i64, "batch_seq": 91, "replay_pass": 1,
            "source_time": null, "emitted_before": 1794944110000000000_i64, "resume_virtual_row": 145
        });
        let state: ReplayState = serde_json::from_value(stored).unwrap();
        assert_eq!(state.segments[0].ns_per_session, 12e9);
        assert_eq!(state.source_time, None);
        let again: ReplayState =
            serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        assert_eq!(again, state);
    }

    #[test]
    fn pending_emits_whole_buckets_in_arrival_order() {
        let mut pending = Pending::new(10, 4);
        pending.add(&[0, 1, 2, 3, 4], &[25, 5, 12, 3, 18]);
        assert_eq!(pending.first_virtual_row(), Some(0));
        assert!(pending.take_due(9, 100).is_none());
        assert_eq!(
            pending.take_due(20, 100).map(|due| due.rows()),
            Some(vec![1, 2, 4])
        );
        assert_eq!(pending.emitted_before, 20);
        assert_eq!(pending.first_virtual_row(), Some(0));
    }

    #[test]
    fn pending_caps_rows_but_emits_at_least_one_bucket() {
        let mut pending = Pending::new(10, 0);
        pending.add(&[7, 8, 9], &[1, 2, 11]);
        assert_eq!(
            pending.take_due(30, 1).map(|due| due.rows()),
            Some(vec![7, 8])
        );
        assert_eq!(pending.emitted_before, 10);
        assert_eq!(pending.take_due(30, 1).map(|due| due.rows()), Some(vec![9]));
    }

    #[test]
    fn buckets_put_back_wait_as_before() {
        let mut pending = Pending::new(10, 0);
        pending.add(&[7, 8, 9], &[1, 12, 25]);
        let due = pending.take_due(30, 100).unwrap();
        assert_eq!(due.row_count(), 3);
        assert_eq!(pending.emitted_before, 30);
        pending.put_back(due);
        assert_eq!((pending.emitted_before, pending.waiting), (0, 3));
        assert_eq!(pending.take_due(30, 1).map(|due| due.rows()), Some(vec![7]));
    }

    #[test]
    fn source_rows_sort_by_row_id() {
        let ids = arrow_array::UInt64Array::from(vec![3, 1, 2]);
        let order = sort_to_indices(&ids, None, None).unwrap();
        let sorted = arrow_select::take::take(&ids, &order, None).unwrap();
        assert_eq!(sorted.as_primitive::<UInt64Type>().values(), &[1, 2, 3]);
    }
}
