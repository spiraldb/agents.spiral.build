//! The replay: SWE-chat as a live, never-ending stream of coding-agent traces.
//!
//! `observations_replay` holds the source as one lane plays it from the Unix epoch: sessions start
//! one after another, a spacing apart, each with its pauses capped, and its rows are stored in the
//! order the lane reaches them (see `build_replay.py`). The replay plays that table in lanes, each
//! at its own point of it and starting over at its end, so the rows the replay emits in a stretch
//! of wall time are one range of row IDs per lane. A lane keeps the table's sessions going at
//! once; the number of lanes follows the number of sessions the replay is asked for.
//!
//! Lane `j` reaches table time `t` of loop `m` at wall time `start(j) + m * loop + t`, where
//! `start(j)` is the replay's origin less the lane's offset into the table: the fractional part of
//! `j` times the golden ratio, of one loop, so any first `n` lanes are spread evenly over it. While
//! the replay runs `n` lanes, lanes `0..n` start sessions; a lane a smaller count leaves out starts
//! none, and plays those it started for at most `DRAIN_NS` more. Each loop of each lane replays a source
//! session as a new session: its IDs get a `~l<lane>r<loop>` suffix, and `replay_pass` and
//! `source_session_id` name the loop and the original session. `observed_time` is when the row
//! arrives.
//!
//! A batch holds the rows the lanes reach in a stretch of wall time `(emitted_before, until]`. Its
//! state (the origin, how many lanes ran from when, and `until`) is what a restart resumes from:
//! which rows the replay emitted follows from it alone.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use arrow_array::{
    Array, ArrayRef, BooleanArray, Int64Array, RecordBatch, StringArray, TimestampNanosecondArray,
    UInt64Array,
};
use arrow_ord::sort::{SortColumn, lexsort_to_indices, sort_to_indices};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use arrow_select::concat::concat_batches;
use arrow_select::filter::filter_record_batch;
use arrow_select::take::take_record_batch;
use futures::TryStreamExt as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use spiral::{Client, ScanOptions, Table};

use crate::arrow_util::{batch_bytes, column, i64_values, read_compact, strings, without};
use crate::platform::{BRANCH, REPLAY};
use crate::subagents::{Children, Spawns, as_child_sessions};

const ROW_ID: &str = "_row_id";
/// When the row's session starts, in table time.
const SESSION_START: &str = "replay_session_start";
/// Columns that identify a session's rows; each loop of each lane gives them new values.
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
/// A batch stops this long before the interval boundary it reaches, so that a row placed exactly
/// on it is never emitted by a clock that has barely passed it.
const DUE_MARGIN_NS: i64 = 1_000_000;
/// The shortest stretch of wall time a batch narrows to when its rows exceed a cap.
const MIN_STRETCH_NS: i64 = 1_000_000;
/// What the replay assumes a row takes before it has emitted one, to size the first batch.
const ROW_BYTES_GUESS: usize = 8 << 10;
/// The most a batch may hold: ScanDAL takes at most 128 MiB in one segment.
const SEGMENT_BYTES: usize = 100 << 20;
/// Splits a read takes at once: its row ranges spread over the whole table, and each costs a
/// storage round trip however few rows it holds.
const READ_STREAMS: usize = 16;
/// How far ahead of a batch a read reaches. A read costs a round trip per lane, so reading a
/// minute ahead serves six batches with one.
const READ_AHEAD_NS: i64 = 60_000_000_000;
/// The most rows a read keeps for later batches, about 185 MB.
const READ_AHEAD_ROWS: usize = 50_000;
/// What the scans that open the replay buffer ahead of the batch they deliver, not the SDK's
/// default gibibyte: they read the whole table, and the replayer's memory is small.
const OPEN_READ_AHEAD: u64 = 64 << 20;
/// How long a lane that stops starting sessions plays those it started: 84% of sessions last less
/// in all. Its reads end with it, so a lower count soon reads less.
const DRAIN_NS: i64 = 3_600_000_000_000;
/// Lane offsets step by this fraction of a loop: any first `n` lanes are evenly spread.
const GOLDEN: f64 = 0.618_033_988_749_894_9;

/// The replay's state after a batch: what a restart resumes from. It is stored as JSON in
/// `replayer_batches.state`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplayState {
    pub batch_seq: i64,
    pub taken_at: i64,
    /// Every row the lanes reach by this wall time has been emitted, and none after it.
    pub emitted_before: i64,
    /// The wall time the lanes count their positions from; absent in the states of the replay
    /// before lanes, which a new replay continues after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<i64>,
    /// How many lanes start sessions, from each wall time on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lanes: Vec<LaneCount>,
    /// How long a replayed session lasts on average. The app turns a number of sessions
    /// replaying at once into a rate of starting them with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ns: Option<i64>,
    /// How far folds had reached when the batch was taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fold: Option<FoldStatus>,
}

/// From wall time `wall` on, lanes `0..lanes` start sessions.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LaneCount {
    pub wall: i64,
    pub lanes: u32,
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

/// Where the last batch's time went, and how far the replay trails the clock after it.
#[derive(Clone, Copy, Debug, Default)]
pub struct BatchTimings {
    /// Finding the lanes' row ranges.
    pub plan: Duration,
    /// Reading them.
    pub read: Duration,
    /// Replaying them into the live table's rows.
    pub shape: Duration,
    pub bytes: usize,
    pub lanes: u32,
    /// How far behind the last interval boundary the batch ends: rows due that it left for the
    /// next batch.
    pub behind: Duration,
}

pub fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or_default()
}

/// What the replay knows of `observations_replay`: each row's table time and its sessions' shape.
#[derive(Debug)]
struct Layout {
    /// Each row's `observed_time`, in row ID order, which is the time order.
    times: Vec<i64>,
    /// How long one loop of a lane lasts: its sessions, a spacing apart.
    loop_ns: i64,
    /// How far apart sessions start in a lane.
    spacing_ns: i64,
    /// How long the longest session lasts, so the latest a lane plays a session after its start.
    longest_ns: i64,
    mean_session_ns: i64,
}

/// One lane's rows in a stretch of wall time: rows `rows` of loop `pass`, whose table time 0 the
/// lane reaches at wall time `base`.
#[derive(Clone, Debug, PartialEq)]
struct Run {
    lane: u32,
    pass: i64,
    base: i64,
    rows: Range<u64>,
}

impl Layout {
    /// The layout of rows with these times, in row order, and these session starts and times.
    fn new(times: Vec<i64>, sessions: &HashMap<i64, i64>) -> Result<Self> {
        if times.windows(2).any(|pair| pair[1] < pair[0]) {
            bail!("{REPLAY} is not in replay order; rebuild it with backend/build_replay.py");
        }
        let count = sessions.len() as i64;
        if count == 0 {
            bail!("{REPLAY} has no sessions");
        }
        let (first, last) = sessions
            .keys()
            .fold((i64::MAX, i64::MIN), |(lo, hi), start| {
                (lo.min(*start), hi.max(*start))
            });
        let spacing_ns = if count > 1 {
            (last - first) / (count - 1)
        } else {
            1
        }
        .max(1);
        let lengths = sessions.iter().map(|(start, end)| end - start);
        Ok(Self {
            times,
            loop_ns: spacing_ns * count,
            spacing_ns,
            longest_ns: lengths.clone().max().unwrap_or(0),
            mean_session_ns: lengths.sum::<i64>() / count,
        })
    }

    /// How far into a loop lane `lane` is at the replay's origin.
    fn offset(&self, lane: u32) -> i64 {
        ((f64::from(lane) * GOLDEN).fract() * self.loop_ns as f64) as i64
    }

    /// The lanes that keep `sessions_per_minute` sessions starting: each starts one a spacing.
    fn lanes_for(&self, sessions_per_minute: f64) -> u32 {
        (sessions_per_minute * self.spacing_ns as f64 / 60e9)
            .round()
            .clamp(1.0, f64::from(u32::MAX)) as u32
    }

    /// The rows each lane reaches in wall times `(from, until]`, some of which may be of
    /// sessions the lane does not play.
    fn runs(&self, lanes: &Lanes, from: i64, until: i64) -> Vec<Run> {
        let mut runs = Vec::new();
        // A lane plays rows for `DRAIN_NS` after it stops starting sessions.
        for lane in 0..lanes.most_since(from - DRAIN_NS) {
            let start = lanes.origin - self.offset(lane);
            let first = ((from - start - self.longest_ns).div_euclid(self.loop_ns) - 1).max(0);
            let last = (until - start).div_euclid(self.loop_ns);
            for loop_index in first..=last {
                let base = start + loop_index * self.loop_ns;
                let rows = self.rows_between(from - base, until - base);
                if !rows.is_empty() {
                    runs.push(Run {
                        lane,
                        pass: loop_index + 1,
                        base,
                        rows,
                    });
                }
            }
        }
        runs
    }

    /// The rows with table times in `(from, until]`.
    fn rows_between(&self, from: i64, until: i64) -> Range<u64> {
        let lo = self.times.partition_point(|time| *time <= from);
        let hi = self.times.partition_point(|time| *time <= until);
        lo as u64..hi.max(lo) as u64
    }
}

/// When the lanes count their positions from, and how many start sessions from when.
#[derive(Clone, Debug, PartialEq)]
struct Lanes {
    origin: i64,
    counts: Vec<LaneCount>,
}

impl Lanes {
    /// How many lanes start sessions at `wall`; none before the first count.
    fn at(&self, wall: i64) -> u32 {
        let after = self.counts.partition_point(|count| count.wall <= wall);
        after.checked_sub(1).map_or(0, |i| self.counts[i].lanes)
    }

    /// The most lanes that start sessions at any time from `wall` on.
    fn most_since(&self, wall: i64) -> u32 {
        let after = self.counts.partition_point(|count| count.wall <= wall);
        self.counts[after.saturating_sub(1)..]
            .iter()
            .map(|count| count.lanes)
            .max()
            .unwrap_or(0)
    }

    /// Whether lane `lane` plays a row at wall time `wall` of a session that started at
    /// `session_start`: the lane started sessions then, and has kept starting them until at most
    /// `DRAIN_NS` before the row.
    fn plays(&self, lane: u32, session_start: i64, wall: i64) -> bool {
        self.at(session_start) > lane && self.fewest_between(session_start, wall - DRAIN_NS) > lane
    }

    /// The fewest lanes that start sessions at any time in `[from, until]`; no limit when the
    /// stretch is empty.
    fn fewest_between(&self, from: i64, until: i64) -> u32 {
        if until < from {
            return u32::MAX;
        }
        let first = self.counts.partition_point(|count| count.wall <= from);
        let last = self.counts.partition_point(|count| count.wall <= until);
        let within = self.counts[first..last].iter().map(|count| count.lanes);
        within.fold(self.at(from), u32::min)
    }

    /// These lanes with `lanes` starting sessions from `wall` on, unless they already do.
    fn changed(mut self, wall: i64, lanes: u32) -> Self {
        if self.counts.last().map(|count| count.lanes) != Some(lanes) {
            let wall = self
                .counts
                .last()
                .map_or(wall, |count| count.wall.max(wall));
            self.counts.push(LaneCount { wall, lanes });
        }
        self
    }

    /// These lanes `delta_ns` later, as after a stop of that long.
    fn shifted(mut self, delta_ns: i64) -> Self {
        self.origin += delta_ns;
        for count in &mut self.counts {
            count.wall += delta_ns;
        }
        self
    }

    /// These lanes without the counts that ended before `wall`.
    fn since(mut self, wall: i64) -> Self {
        let after = self.counts.partition_point(|count| count.wall <= wall);
        self.counts.drain(..after.saturating_sub(1));
        self
    }
}

/// A started replay: its lanes, what it has emitted, and the next batch's number.
struct Started {
    lanes: Lanes,
    emitted_before: i64,
    batch_seq: i64,
    /// Rows read ahead for these lanes, which later batches take until they pass its end.
    ahead: Option<ReadAhead>,
}

/// The rows the lanes reach in wall times `(from, until]`, read at once.
struct ReadAhead {
    from: i64,
    until: i64,
    rows: Rows,
}

/// The replay of `observations_replay` into `observations_live`: which rows each batch holds.
///
/// `start` sets it up from a batch's state, or fresh; `take` returns the next due batch, as the
/// live table's rows, with the state after it.
pub struct Replay {
    table: Table,
    layout: Layout,
    spawns: Spawns,
    /// The bytes a replayed row has taken, on average in the last batch.
    row_bytes: usize,
    timings: BatchTimings,
    interval_ns: i64,
    backfill_ns: i64,
    run: Option<Started>,
}

impl Replay {
    pub async fn open(
        client: &Client,
        source_project: &str,
        interval_ns: i64,
        backfill_ns: i64,
    ) -> Result<Self> {
        let head = client.project(source_project)?.branch(BRANCH).await?;
        let table = head
            .table(REPLAY)
            .await
            .with_context(|| format!("{REPLAY}; build it with backend/build_replay.py"))?;
        let layout = read_layout(&table).await?;
        let spawns = Spawns::read(&table)
            .await
            .context("the Task calls of the source")?;
        Ok(Self {
            table,
            layout,
            spawns,
            row_bytes: ROW_BYTES_GUESS,
            timings: BatchTimings::default(),
            interval_ns,
            backfill_ns,
            run: None,
        })
    }

    /// How many rows the replay table holds.
    pub fn rows(&self) -> usize {
        self.layout.times.len()
    }

    /// Where the last batch's time went.
    pub fn timings(&self) -> BatchTimings {
        self.timings
    }

    /// Resume after `state`'s batch, or start fresh when it is None. `stopped` shifts the replay
    /// by the time since that batch, as after a stop; otherwise it continues where it is. Either
    /// way the lanes for `sessions_per_minute` start sessions from now on.
    pub fn start(
        &mut self,
        state: Option<&ReplayState>,
        sessions_per_minute: f64,
        now_ns: i64,
        stopped: bool,
    ) {
        let count = self.layout.lanes_for(sessions_per_minute);
        let (lanes, emitted_before, batch_seq) = match state {
            Some(
                state @ ReplayState {
                    origin: Some(origin),
                    ..
                },
            ) => {
                let shift = if stopped { now_ns - state.taken_at } else { 0 };
                let lanes = Lanes {
                    origin: *origin,
                    counts: state.lanes.clone(),
                };
                (
                    lanes.shifted(shift).changed(now_ns, count),
                    state.emitted_before + shift,
                    state.batch_seq + 1,
                )
            }
            // Afresh, and after the replay before lanes, whose sessions keep their own IDs, the
            // backfill already has sessions.
            _ => {
                let origin = now_ns - self.backfill_ns;
                let batch_seq = state.map_or(0, |state| state.batch_seq + 1);
                (
                    Lanes::empty(origin).changed(origin, count),
                    origin,
                    batch_seq,
                )
            }
        };
        self.run = Some(Started {
            lanes,
            emitted_before,
            batch_seq,
            ahead: None,
        });
    }

    /// The next due batch as `observations_live` rows, and the state after it. A stretch of time
    /// without rows only moves the replay on.
    pub async fn take(
        &mut self,
        now_ns: i64,
        max_rows: usize,
        max_bytes: usize,
    ) -> Result<Option<(RecordBatch, ReplayState)>> {
        // Batches come once an interval: they take the rows due by the last interval boundary.
        let due_by = (now_ns - DUE_MARGIN_NS).div_euclid(self.interval_ns) * self.interval_ns;
        loop {
            let run = self
                .run
                .as_ref()
                .ok_or_else(|| anyhow!("start the replay first"))?;
            let (lanes, from) = (run.lanes.clone(), run.emitted_before);
            if due_by <= from {
                return Ok(None);
            }
            let started = Instant::now();
            let row_cap = max_rows.min(max_bytes / self.row_bytes.max(1)).max(1);
            let (mut until, mut runs) = self.within_cap(&lanes, from, due_by, row_cap);
            let mut plan = started.elapsed();
            let reading = Instant::now();
            let ahead = self.read_ahead(&lanes, from, until).await?;
            let read = reading.elapsed();
            // The cap follows the size rows have had; a batch of larger rows narrows until it fits.
            let (batch, shape) = loop {
                let shaping = Instant::now();
                let batch = self.replayed(&ahead.rows, &runs, &lanes)?;
                let fits = batch
                    .as_ref()
                    .is_none_or(|batch| batch_bytes(batch) <= SEGMENT_BYTES);
                if fits || until - from <= MIN_STRETCH_NS {
                    break (batch, shaping.elapsed());
                }
                let planning = Instant::now();
                let cap = batch.map_or(1, |batch| (batch.num_rows() / 2).max(1));
                (until, runs) = self.within_cap(&lanes, from, until, cap);
                plan += planning.elapsed();
            };
            let run = self.run.as_mut().expect("a started replay");
            run.emitted_before = until;
            run.lanes = lanes.since(until - self.layout.longest_ns);
            run.ahead = Some(ahead);
            let Some(batch) = batch else {
                continue;
            };
            let bytes = batch_bytes(&batch);
            self.row_bytes = bytes / batch.num_rows();
            let shaping = Instant::now();
            let rows = live_rows(&batch, run.batch_seq, &self.spawns)?;
            self.timings = BatchTimings {
                plan,
                read,
                shape: shape + shaping.elapsed(),
                bytes,
                lanes: run.lanes.at(until),
                behind: Duration::from_nanos((due_by - until).max(0) as u64),
            };
            let state = ReplayState {
                batch_seq: run.batch_seq,
                taken_at: self::now_ns(),
                emitted_before: until,
                origin: Some(run.lanes.origin),
                lanes: run.lanes.counts.clone(),
                session_ns: Some(self.layout.mean_session_ns),
                fold: None,
            };
            run.batch_seq += 1;
            return Ok(Some((rows, state)));
        }
    }

    /// The end of the longest stretch from `from` to at most `until` whose runs hold at most
    /// `cap` rows, and those runs; at least `MIN_STRETCH_NS` however many rows that holds.
    fn within_cap(&self, lanes: &Lanes, from: i64, until: i64, cap: usize) -> (i64, Vec<Run>) {
        let rows = |runs: &[Run]| -> usize {
            runs.iter()
                .map(|run| (run.rows.end - run.rows.start) as usize)
                .sum()
        };
        let mut until = until;
        let mut runs = self.layout.runs(lanes, from, until);
        while rows(&runs) > cap && until - from > MIN_STRETCH_NS {
            until = from + ((until - from) / 2).max(MIN_STRETCH_NS);
            runs = self.layout.runs(lanes, from, until);
        }
        (until, runs)
    }

    /// Rows read ahead that hold every row the lanes reach in `(from, until]`: those already read,
    /// or a new read from `from` up to `READ_AHEAD_NS` past `until`, of at most `READ_AHEAD_ROWS`.
    async fn read_ahead(&mut self, lanes: &Lanes, from: i64, until: i64) -> Result<ReadAhead> {
        let run = self.run.as_mut().expect("a started replay");
        if let Some(ahead) = run.ahead.take()
            && ahead.from <= from
            && until <= ahead.until
        {
            return Ok(ahead);
        }
        let (mut end, mut runs) =
            self.within_cap(lanes, from, until + READ_AHEAD_NS, READ_AHEAD_ROWS);
        if end < until {
            end = until;
            runs = self.layout.runs(lanes, from, until);
        }
        Ok(ReadAhead {
            from,
            until: end,
            rows: self.read(&runs).await?,
        })
    }

    /// The rows of `runs`, each once, in row ID order.
    async fn read(&self, runs: &[Run]) -> Result<Rows> {
        let mut ranges: Vec<Range<u64>> = runs.iter().map(|run| run.rows.clone()).collect();
        ranges.sort_unstable_by_key(|range| range.start);
        let mut merged: Vec<Range<u64>> = Vec::with_capacity(ranges.len());
        for range in ranges {
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        if merged.is_empty() {
            return Ok(Rows::default());
        }
        let wanted: u64 = merged.iter().map(|range| range.end - range.start).sum();
        let scan = self
            .table
            .scan(ScanOptions {
                row_ids: Some(merged),
                row_id_column: Some(ROW_ID.to_owned()),
                partitioned: true,
                max_streams: Some(READ_STREAMS),
                ..ScanOptions::default()
            })
            .await?;
        let batch = read_compact(scan).await?;
        if batch.num_rows() as u64 != wanted {
            bail!("{REPLAY} returned {} of {wanted} rows", batch.num_rows());
        }
        let order = sort_to_indices(column(&batch, ROW_ID)?, None, None)?;
        let batch = take_record_batch(&batch, &order)?;
        let ids = i64_values(column(&batch, ROW_ID)?.as_ref())?
            .into_iter()
            .map(|id| id.map(|id| id as u64))
            .collect::<Option<Vec<u64>>>()
            .ok_or_else(|| anyhow!("a row of {REPLAY} has no row ID"))?;
        Ok(Rows {
            batch: Some(without(&batch, ROW_ID)?),
            ids,
        })
    }

    /// The rows of `runs` as their lanes replay them, in arrival order: each lane keeps only the
    /// rows of sessions it started. None when no lane keeps any.
    fn replayed(&self, rows: &Rows, runs: &[Run], lanes: &Lanes) -> Result<Option<RecordBatch>> {
        let Some(batch) = &rows.batch else {
            return Ok(None);
        };
        let session_starts = i64_values(column(batch, SESSION_START)?.as_ref())?;
        let times = i64_values(column(batch, "observed_time")?.as_ref())?;
        let mut parts = Vec::with_capacity(runs.len());
        for run in runs {
            let first = rows.ids.partition_point(|id| *id < run.rows.start);
            let count = (run.rows.end - run.rows.start) as usize;
            if rows.ids.get(first + count - 1) != Some(&(run.rows.end - 1)) {
                bail!("{REPLAY} did not return rows {:?}", run.rows);
            }
            let played: BooleanArray = (first..first + count)
                .map(|i| {
                    let (start, time) = (session_starts[i]?, times[i]?);
                    Some(lanes.plays(run.lane, run.base + start, run.base + time))
                })
                .collect();
            let part = filter_record_batch(&batch.slice(first, count), &played)?;
            if part.num_rows() > 0 {
                parts.push(replay_rows(&part, run)?);
            }
        }
        if parts.is_empty() {
            return Ok(None);
        }
        let batch = concat_batches(&parts[0].schema(), &parts)?;
        let positions = UInt64Array::from_iter_values(0..batch.num_rows() as u64);
        let order = lexsort_to_indices(
            &[
                SortColumn {
                    values: Arc::clone(column(&batch, "observed_time")?),
                    options: None,
                },
                SortColumn {
                    values: Arc::new(positions),
                    options: None,
                },
            ],
            None,
        )?;
        Ok(Some(take_record_batch(&batch, &order)?))
    }
}

impl Lanes {
    fn empty(origin: i64) -> Self {
        Self {
            origin,
            counts: Vec::new(),
        }
    }
}

/// Rows read for a batch, with their row IDs, both in row ID order.
#[derive(Default)]
struct Rows {
    batch: Option<RecordBatch>,
    ids: Vec<u64>,
}

/// Every row's table time, and each session's start and last time, read with one linear scan.
async fn read_layout(table: &Table) -> Result<Layout> {
    let scan = table
        .scan(ScanOptions {
            columns: Some(vec!["observed_time".to_owned(), SESSION_START.to_owned()]),
            row_id_column: Some(ROW_ID.to_owned()),
            read_ahead_bytes: Some(OPEN_READ_AHEAD),
            ..ScanOptions::default()
        })
        .await?;
    let rows: u64 = scan
        .splits()
        .iter()
        .map(|split| split.rows.end - split.rows.start)
        .sum();
    let mut stream = scan.into_stream();
    let mut times: Vec<i64> = Vec::with_capacity(rows as usize);
    let mut sessions: HashMap<i64, i64> = HashMap::new();
    while let Some(batch) = stream.try_next().await? {
        let ids = i64_values(column(&batch, ROW_ID)?.as_ref())?;
        let observed = i64_values(column(&batch, "observed_time")?.as_ref())?;
        let starts = i64_values(column(&batch, SESSION_START)?.as_ref())?;
        for ((id, time), start) in ids.into_iter().zip(observed).zip(starts) {
            let (Some(id), Some(time), Some(start)) = (id, time, start) else {
                bail!("a row of {REPLAY} lacks its row ID, observed_time or {SESSION_START}");
            };
            let id = id as usize;
            if times.len() <= id {
                times.resize(id + 1, i64::MIN);
            }
            times[id] = time;
            let end = sessions.entry(start).or_insert(time);
            *end = (*end).max(time);
        }
    }
    if times.contains(&i64::MIN) {
        bail!("{REPLAY} has gaps in its row IDs; rebuild it with backend/build_replay.py");
    }
    Layout::new(times, &sessions)
}

/// The rows of `run` as its lane replays them: timestamps moved to the wall times the lane reaches
/// them, new IDs, and the lineage columns.
fn replay_rows(rows: &RecordBatch, run: &Run) -> Result<RecordBatch> {
    let rows = without(rows, SESSION_START)?;
    let count = rows.num_rows();
    let mut replaced: HashMap<&str, ArrayRef> = HashMap::new();
    for name in TIME_COLUMNS {
        let source = column(&rows, name)?;
        let timezone = match source.data_type() {
            DataType::Timestamp(TimeUnit::Nanosecond, timezone) => timezone.clone(),
            other => bail!("{name} is {other}, not a nanosecond timestamp"),
        };
        let placed: Vec<Option<i64>> = i64_values(source.as_ref())?
            .into_iter()
            .map(|time| time.map(|time| time + run.base))
            .collect();
        replaced.insert(
            name,
            Arc::new(TimestampNanosecondArray::from(placed).with_timezone_opt(timezone)),
        );
    }
    let suffix = format!("~l{}r{}", run.lane, run.pass);
    for name in ID_COLUMNS {
        let ids = strings(column(&rows, name)?.as_ref())?;
        let suffixed: StringArray = ids
            .iter()
            .map(|id| id.map(|id| format!("{id}{suffix}")))
            .collect();
        replaced.insert(
            name,
            arrow_cast::cast(&suffixed, column(&rows, name)?.data_type())?,
        );
    }
    let sessions = strings(column(&rows, "session_id")?.as_ref())?;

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
    columns.push(Arc::new(Int64Array::from(vec![run.pass; count])));
    fields.push(Field::new("source_session_id", DataType::Utf8, true));
    columns.push(Arc::new(sessions));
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
    } = as_child_sessions(rows, spawns)?;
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

#[cfg(test)]
mod tests {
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
    fn states_of_the_replay_before_lanes_read_without_lanes() {
        let stored = json!({
            "segments": [{"wall": 1794942307809595000_i64, "position": 0.0, "realtime_ns": 1800000000000_i64, "ns_per_session": 12000000000.0}],
            "taken_at": 1794944118135615000_i64, "batch_seq": 91, "replay_pass": 1,
            "source_time": null, "emitted_before": 1794944110000000000_i64, "resume_virtual_row": 145
        });
        let state: ReplayState = serde_json::from_value(stored).unwrap();
        assert_eq!((state.batch_seq, state.origin), (91, None));
        assert!(state.lanes.is_empty());
        let lanes = ReplayState {
            origin: Some(5),
            lanes: vec![LaneCount { wall: 5, lanes: 3 }],
            ..state
        };
        let again: ReplayState =
            serde_json::from_value(serde_json::to_value(&lanes).unwrap()).unwrap();
        assert_eq!(again, lanes);
    }

    /// Three sessions 10 apart, the first 25 long, the others 5: rows at these table times.
    fn layout() -> Layout {
        let sessions = HashMap::from([(0, 25), (10, 15), (20, 25)]);
        Layout::new(vec![0, 5, 10, 12, 15, 20, 25, 25], &sessions).unwrap()
    }

    #[test]
    fn a_layout_measures_its_sessions() {
        let layout = layout();
        assert_eq!(
            (layout.spacing_ns, layout.loop_ns, layout.longest_ns),
            (10, 30, 25)
        );
        assert_eq!(layout.mean_session_ns, (25 + 5 + 5) / 3);
        // One lane starts a session every 10 ns: 6e9 a minute.
        assert_eq!(layout.lanes_for(12e9), 2);
        assert_eq!(layout.lanes_for(0.1), 1);
        assert!(Layout::new(vec![3, 1], &HashMap::from([(0, 3)])).is_err());
    }

    #[test]
    fn lanes_are_spread_over_a_loop() {
        let layout = Layout::new(
            (0..1000).collect(),
            &(0..100).map(|s| (s * 10, s * 10 + 9)).collect(),
        )
        .unwrap();
        let mut offsets: Vec<i64> = (0..8).map(|lane| layout.offset(lane)).collect();
        assert_eq!(offsets[0], 0);
        offsets.sort_unstable();
        let gaps: Vec<i64> = offsets
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .chain([1000 - offsets[7]])
            .collect();
        // Golden-ratio steps leave gaps of at most three sizes (the three-gap theorem), none far
        // below an even share of the loop.
        assert!(gaps.iter().all(|gap| *gap >= 1000 / 16), "{gaps:?}");
    }

    #[test]
    fn a_lane_reaches_one_row_range_per_loop() {
        let layout = layout();
        let lanes = Lanes {
            origin: 1_000,
            counts: vec![LaneCount {
                wall: 1_000,
                lanes: 1,
            }],
        };
        // Lane 0 reaches table time t of loop 0 at 1000 + t, and of loop 1 at 1030 + t.
        assert_eq!(
            layout.runs(&lanes, 1_004, 1_012),
            vec![Run {
                lane: 0,
                pass: 1,
                base: 1_000,
                rows: 1..4
            }]
        );
        let across = layout.runs(&lanes, 1_024, 1_035);
        assert_eq!(
            across,
            vec![
                Run {
                    lane: 0,
                    pass: 1,
                    base: 1_000,
                    rows: 6..8
                },
                Run {
                    lane: 0,
                    pass: 2,
                    base: 1_030,
                    rows: 0..2
                },
            ]
        );
    }

    #[test]
    fn lane_counts_change_for_sessions_that_start_later() {
        let lanes = Lanes::empty(100).changed(100, 3).changed(150, 1);
        assert_eq!((lanes.at(99), lanes.at(100), lanes.at(160)), (0, 3, 1));
        assert_eq!(lanes.most_since(120), 3);
        assert_eq!(lanes.most_since(150), 1);
        assert_eq!(lanes.fewest_between(120, 160), 1);
        assert_eq!(lanes.fewest_between(100, 140), 3);
        assert_eq!(lanes.fewest_between(160, 120), u32::MAX);
        // Lane 2, off from 150, plays its sessions for less than DRAIN_NS more, and starts none
        // after 150.
        assert!(lanes.plays(2, 120, 149 + DRAIN_NS));
        assert!(!lanes.plays(2, 120, 150 + DRAIN_NS));
        assert!(!lanes.plays(2, 160, 170));
        assert!(lanes.plays(0, 120, 151 + DRAIN_NS));
        assert_eq!(lanes.clone().changed(200, 1), lanes);
        // A change never goes back before the last.
        assert_eq!(
            lanes.clone().changed(90, 2).counts.last().unwrap().wall,
            150
        );
        let later = lanes.clone().shifted(50);
        assert_eq!((later.origin, later.at(160), later.at(200)), (150, 3, 1));
        assert_eq!(
            lanes.since(170).counts,
            vec![LaneCount {
                wall: 150,
                lanes: 1
            }]
        );
    }
}
