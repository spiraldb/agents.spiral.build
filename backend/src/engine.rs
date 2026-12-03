//! The replay: SWE-chat as a live stream of coding-agent sessions, as many at once as asked for.
//!
//! `replay_pool` holds SWE-chat sessions of similar size and length, every timestamp the time
//! since its session's first event (see `build_pool.py`). The replay reads it into memory once and
//! plays it with players: while the replay runs `n` players, players `0..n` each play one pool
//! session after another, back to back, at their original pace. Which sessions a player plays, and
//! how far into the first it joins, follow from a hash of the player and the group it joined with,
//! so players that join together play different sessions from random points of them, and the
//! replay carries the steady load of `n` sessions from its first batch. A smaller count stops the
//! players that joined last at once; a larger one adds a group that joins then.
//!
//! Each session a player plays is a new session: its IDs get a `~p<player>g<group>k<turn>` suffix,
//! `replay_pass` holds the turn and `source_session_id` the pool session's own ID. `observed_time`
//! is when the row arrives.
//!
//! A batch holds the rows the players reach in a stretch of wall time `(emitted_before, until]`.
//! Its state (which players play since when, and `until`) is what a restart resumes from: which
//! rows the replay emitted follows from it and the pool alone.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use arrow_array::{
    Array, ArrayRef, BooleanArray, Int64Array, RecordBatch, StringArray, TimestampNanosecondArray,
};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use arrow_select::interleave::interleave_record_batch;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use spiral::{Client, ScanOptions, Table};

use crate::arrow_util::{batch_bytes, cast_to, column, i64_values, read_batches, strings, without};
use crate::platform::{BRANCH, POOL};
use crate::subagents::{Children, Spawns, as_child_sessions};

const ROW_ID: &str = "_row_id";
/// The pool session a row belongs to, numbered from 0.
const POOL_SESSION: &str = "pool_session";
/// Columns that identify a session's rows; each session a player plays gives them new values.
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
/// The most a batch may hold: ScanDAL takes at most 128 MiB in one segment.
const SEGMENT_BYTES: usize = 100 << 20;
/// What the scans that read the pool buffer ahead of the batch they deliver, not the SDK's
/// default gibibyte.
const READ_AHEAD_BYTES: u64 = 64 << 20;
/// The shortest a pool session lasts for its player, which starts its next session as it ends.
const MIN_SESSION_NS: i64 = 1_000_000_000;
/// Salts the hash that places a player in its first session.
const ENTRY_SALT: u64 = 0x5EED_0FE2_7E00_0000;

/// The replay's state after a batch: what a restart resumes from. It is stored as JSON in
/// `replayer_batches.state`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplayState {
    pub batch_seq: i64,
    pub taken_at: i64,
    /// Every row the players reach by this wall time has been emitted, and none after it.
    pub emitted_before: i64,
    /// The players, in the groups they joined in; empty in the states of the replays before the
    /// pool, which a new replay continues after.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub players: Vec<PlayerGroup>,
    /// The number the next group of players takes.
    #[serde(default)]
    pub next_group: u64,
    /// How far folds had reached when the batch was taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fold: Option<FoldStatus>,
}

/// `count` players that joined the replay together at wall time `since`. `group` numbers the
/// groups in the order they joined, so that a player's sessions differ from those of the player of
/// that number before it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlayerGroup {
    pub count: u32,
    pub since: i64,
    pub group: u64,
}

/// How far folds have reached: the newest batch in `events`, and the batches ingested
/// after it, which wait for a fold.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FoldStatus {
    pub batch: Option<i64>,
    /// A row ID the watcher saw in the table: rows that later folds append follow it.
    pub row: Option<u64>,
    pub waiting: i64,
    /// How long the oldest waiting batch has waited.
    pub lag_ms: i64,
    pub measured_at_ms: i64,
}

/// Where the last batch's time went, and how far the replay trails the clock after it.
#[derive(Clone, Copy, Debug, Default)]
pub struct BatchTimings {
    /// Finding the rows the players reach.
    pub gather: Duration,
    /// Turning them into the live table's rows.
    pub shape: Duration,
    pub bytes: usize,
    pub players: u32,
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

/// `replay_pool` in memory: its rows as the scan returned them, and each session's rows in
/// the order they arrive.
struct Pool {
    batches: Vec<RecordBatch>,
    sessions: Vec<PoolSession>,
    /// The bytes a row takes, on average.
    row_bytes: usize,
}

struct PoolSession {
    /// Its rows, as (batch, row) of the pool's batches.
    rows: Vec<(usize, usize)>,
    /// When each row arrives, since the session's first event.
    observed: Vec<i64>,
    /// How long the session lasts: its player starts the next one when it ends.
    length_ns: i64,
}

/// One session a player plays: its `turn`th since the player joined, and the wall time of its first
/// event, which is before the player joined in its first turn.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Turn {
    turn: u64,
    session: usize,
    start: i64,
}

impl Pool {
    /// The pool of `batches`, which hold `POOL_SESSION`, `observed_time` and the row ID.
    fn new(read: Vec<RecordBatch>) -> Result<Self> {
        let Some(first) = read.first() else {
            bail!("{POOL} is empty; build it with backend/build_pool.py");
        };
        let schema = without(&without(first, ROW_ID)?, POOL_SESSION)?.schema();
        // Each session's rows as (observed, row ID, batch, row): row IDs order rows that arrive
        // at once as the table stores them.
        let mut rows: Vec<Vec<(i64, i64, usize, usize)>> = Vec::new();
        let mut batches = Vec::with_capacity(read.len());
        for (index, batch) in read.into_iter().enumerate() {
            let sessions = i64_values(column(&batch, POOL_SESSION)?.as_ref())?;
            let observed = i64_values(column(&batch, "observed_time")?.as_ref())?;
            let ids = i64_values(column(&batch, ROW_ID)?.as_ref())?;
            for (row, ((session, time), id)) in
                sessions.into_iter().zip(observed).zip(ids).enumerate()
            {
                let (Some(session), Some(time), Some(id)) = (session, time, id) else {
                    bail!("a row of {POOL} lacks its {POOL_SESSION}, observed_time or row ID");
                };
                let session = usize::try_from(session).context("a negative pool session")?;
                if rows.len() <= session {
                    rows.resize_with(session + 1, Vec::new);
                }
                rows[session].push((time, id, index, row));
            }
            batches.push(cast_to(
                &without(&without(&batch, ROW_ID)?, POOL_SESSION)?,
                &schema,
            )?);
        }
        let sessions = rows
            .into_iter()
            .enumerate()
            .map(|(session, mut rows)| {
                rows.sort_unstable();
                let Some(last) = rows.last() else {
                    bail!("{POOL} has no rows of pool session {session}; rebuild it with backend/build_pool.py");
                };
                Ok(PoolSession {
                    length_ns: last.0.max(MIN_SESSION_NS),
                    observed: rows.iter().map(|row| row.0).collect(),
                    rows: rows.iter().map(|row| (row.2, row.3)).collect(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let count: usize = batches.iter().map(RecordBatch::num_rows).sum();
        let bytes: usize = batches.iter().map(batch_bytes).sum();
        Ok(Self {
            batches,
            sessions,
            row_bytes: (bytes / count.max(1)).max(1),
        })
    }

    fn end(&self, turn: &Turn) -> i64 {
        turn.start + self.sessions[turn.session].length_ns
    }

    /// The session player `player` of `group` plays first: one at random, which it joins at a
    /// random point when the group joins.
    fn first_turn(&self, player: u32, group: &PlayerGroup) -> Turn {
        let seed = seed(player, group.group);
        let session = self.pick(seed, 0);
        let length = self.sessions[session].length_ns;
        let entry = (unit(mix(seed ^ ENTRY_SALT)) * length as f64) as i64;
        Turn {
            turn: 0,
            session,
            start: group.since - entry,
        }
    }

    /// The session player `player` of group `group` plays after `turn`, from when `turn` ends.
    fn next_turn(&self, player: u32, group: u64, turn: &Turn) -> Turn {
        let next = turn.turn + 1;
        Turn {
            turn: next,
            session: self.pick(seed(player, group), next),
            start: self.end(turn),
        }
    }

    fn pick(&self, seed: u64, turn: u64) -> usize {
        let hash = mix(seed ^ turn.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        (hash % self.sessions.len() as u64) as usize
    }
}

/// splitmix64's finalizer: a well-spread hash of `x`, the same on every platform and release.
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn seed(player: u32, group: u64) -> u64 {
    mix(mix(group) ^ u64::from(player))
}

/// A hash as a fraction in `[0, 1)`.
fn unit(hash: u64) -> f64 {
    (hash >> 11) as f64 / (1_u64 << 53) as f64
}

/// The players, in the groups they joined in: players `0..n` in order.
#[derive(Clone, Debug, Default, PartialEq)]
struct Cast {
    groups: Vec<PlayerGroup>,
    next_group: u64,
}

impl Cast {
    fn players(&self) -> u32 {
        self.groups.iter().map(|group| group.count).sum()
    }

    /// `players` playing from `wall` on: a larger count adds a group that joins then, a smaller
    /// one stops the players that joined last.
    fn changed(mut self, wall: i64, players: u32) -> Self {
        let playing = self.players();
        if players > playing {
            self.groups.push(PlayerGroup {
                count: players - playing,
                since: wall,
                group: self.next_group,
            });
            self.next_group += 1;
        } else {
            let mut left = players;
            self.groups.retain_mut(|group| {
                group.count = group.count.min(left);
                left -= group.count;
                group.count > 0
            });
        }
        self
    }

    fn shifted(mut self, delta_ns: i64) -> Self {
        for group in &mut self.groups {
            group.since += delta_ns;
        }
        self
    }

    /// Each player, in order, with its group.
    fn members(&self) -> impl Iterator<Item = (u32, &PlayerGroup)> {
        self.groups
            .iter()
            .scan(0_u32, |first, group| {
                let players = *first..*first + group.count;
                *first = players.end;
                Some(players.map(move |player| (player, group)))
            })
            .flatten()
    }
}

/// A started replay: who plays, and how far it has emitted.
struct Started {
    cast: Cast,
    emitted_before: i64,
    batch_seq: i64,
    /// Each player's first session that holds rows after `emitted_before`, in player order.
    turns: Vec<Turn>,
}

/// A row a player reaches: when, in which of its sessions, and which row of the pool.
#[derive(Clone, Copy, Debug)]
struct Due {
    wall: i64,
    player: u32,
    group: u64,
    turn: Turn,
    row: (usize, usize),
}

pub struct Replay {
    pool: Pool,
    spawns: Spawns,
    timings: BatchTimings,
    interval_ns: i64,
    run: Option<Started>,
}

impl Replay {
    pub async fn open(client: &Client, project: &str, interval_ns: i64) -> Result<Self> {
        let head = client.project(project)?.branch(BRANCH).await?;
        let table = head
            .table(POOL)
            .await
            .with_context(|| format!("{POOL}; build it with backend/build_pool.py"))?;
        let pool = read_pool(&table).await?;
        let spawns = Spawns::read(&table)
            .await
            .context("the Task calls of the pool")?;
        Ok(Self {
            pool,
            spawns,
            timings: BatchTimings::default(),
            interval_ns,
            run: None,
        })
    }

    /// How many sessions and rows the pool holds.
    pub fn pool_size(&self) -> (usize, usize) {
        let rows = self.pool.sessions.iter().map(|s| s.rows.len()).sum();
        (self.pool.sessions.len(), rows)
    }

    /// Where the last batch's time went.
    pub fn timings(&self) -> BatchTimings {
        self.timings
    }

    /// Resume after `state`'s batch, or start afresh when it is None. `stopped` shifts the replay
    /// by the time since that batch, as after a stop; otherwise it continues where it is. Either
    /// way `players` play from now on.
    pub fn start(&mut self, state: Option<&ReplayState>, players: u32, now_ns: i64, stopped: bool) {
        let (cast, emitted_before, batch_seq) = match state {
            Some(state) if !state.players.is_empty() => {
                let shift = if stopped { now_ns - state.taken_at } else { 0 };
                let cast = Cast {
                    groups: state.players.clone(),
                    next_group: state.next_group,
                };
                (
                    cast.shifted(shift).changed(now_ns, players),
                    state.emitted_before + shift,
                    state.batch_seq + 1,
                )
            }
            // Afresh, and after a replay before the pool, whose sessions keep their own IDs.
            _ => (
                Cast::default().changed(now_ns, players),
                now_ns,
                state.map_or(0, |state| state.batch_seq + 1),
            ),
        };
        let pool = &self.pool;
        let turns = cast
            .members()
            .map(|(player, group)| {
                let mut turn = pool.first_turn(player, group);
                while pool.end(&turn) <= emitted_before {
                    turn = pool.next_turn(player, group.group, &turn);
                }
                turn
            })
            .collect();
        self.run = Some(Started {
            cast,
            emitted_before,
            batch_seq,
            turns,
        });
    }

    /// The next due batch as `events` rows, and the state after it; None when no row is
    /// due yet.
    pub fn take(
        &mut self,
        now_ns: i64,
        max_rows: usize,
        max_bytes: usize,
    ) -> Result<Option<(RecordBatch, ReplayState)>> {
        if self.run.is_none() {
            bail!("start the replay first");
        }
        // Batches come once an interval: they take the rows due by the last interval boundary.
        let due_by = (now_ns - DUE_MARGIN_NS).div_euclid(self.interval_ns) * self.interval_ns;
        let gathering = Instant::now();
        let cap = max_rows.min(max_bytes / self.pool.row_bytes).max(1);
        let Some((mut due, mut until)) = self.next_due(due_by, cap) else {
            return Ok(None);
        };
        let gather = gathering.elapsed();
        let shaping = Instant::now();
        // The cap follows the rows' average size; a batch of larger rows narrows until it fits.
        let mut batch = self.replayed(&due)?;
        while batch_bytes(&batch) > SEGMENT_BYTES && due.len() > 1 {
            let half = due.len() / 2;
            until = narrowed(&mut due, half);
            batch = self.replayed(&due)?;
        }
        self.emitted(until);
        let run = self.run.as_mut().expect("a started replay");
        let rows = live_rows(&batch, run.batch_seq, &self.spawns)?;
        self.timings = BatchTimings {
            gather,
            shape: shaping.elapsed(),
            bytes: batch_bytes(&batch),
            players: run.cast.players(),
            behind: Duration::from_nanos((due_by - until).max(0) as u64),
        };
        let state = ReplayState {
            batch_seq: run.batch_seq,
            taken_at: self::now_ns(),
            emitted_before: until,
            players: run.cast.groups.clone(),
            next_group: run.cast.next_group,
            fold: None,
        };
        run.batch_seq += 1;
        Ok(Some((rows, state)))
    }

    /// The rows of the next batch due by `due_by`, and when they end: at most `cap` rows, and at
    /// most an interval's, so a replay that fell behind gathers no more than one batch at a time.
    /// A stretch without rows only moves the replay on. None once every row due has been emitted.
    fn next_due(&mut self, due_by: i64, cap: usize) -> Option<(Vec<Due>, i64)> {
        loop {
            let run = self.run.as_ref().expect("a started replay");
            let from = run.emitted_before;
            if due_by <= from {
                return None;
            }
            let end = due_by.min(from + self.interval_ns);
            let mut due = self.due(run, from, end);
            if due.is_empty() {
                self.emitted(end);
                continue;
            }
            let until = if due.len() > cap {
                narrowed(&mut due, cap)
            } else {
                end
            };
            return Some((due, until));
        }
    }

    /// The rows the players reach in `(from, until]`, in the order they arrive.
    fn due(&self, run: &Started, from: i64, until: i64) -> Vec<Due> {
        let mut due = Vec::new();
        for ((player, group), first) in run.cast.members().zip(&run.turns) {
            // A player plays only what arrives after it joined.
            let after = from.max(group.since);
            let mut turn = *first;
            while turn.start <= until {
                let session = &self.pool.sessions[turn.session];
                let begin = session
                    .observed
                    .partition_point(|t| turn.start + t <= after);
                let end = session
                    .observed
                    .partition_point(|t| turn.start + t <= until);
                due.extend((begin..end).map(|i| Due {
                    wall: turn.start + session.observed[i],
                    player,
                    group: group.group,
                    turn,
                    row: session.rows[i],
                }));
                turn = self.pool.next_turn(player, group.group, &turn);
            }
        }
        due.sort_unstable_by_key(|due| (due.wall, due.player, due.turn.turn, due.row));
        due
    }

    /// Every row the players reach by `until` has been emitted.
    fn emitted(&mut self, until: i64) {
        let pool = &self.pool;
        let run = self.run.as_mut().expect("a started replay");
        run.emitted_before = until;
        for ((player, group), turn) in run.cast.members().zip(run.turns.iter_mut()) {
            while pool.end(turn) <= until {
                *turn = pool.next_turn(player, group.group, turn);
            }
        }
    }

    /// The pool rows of `due` as their players replay them: timestamps moved to the wall times the
    /// players reach them, new IDs, and the lineage columns.
    fn replayed(&self, due: &[Due]) -> Result<RecordBatch> {
        let batches: Vec<&RecordBatch> = self.pool.batches.iter().collect();
        let indices: Vec<(usize, usize)> = due.iter().map(|due| due.row).collect();
        let rows = interleave_record_batch(&batches, &indices)?;
        let mut replaced: HashMap<&str, ArrayRef> = HashMap::new();
        for name in TIME_COLUMNS {
            let source = column(&rows, name)?;
            let timezone = match source.data_type() {
                DataType::Timestamp(TimeUnit::Nanosecond, timezone) => timezone.clone(),
                other => bail!("{name} is {other}, not a nanosecond timestamp"),
            };
            let placed: TimestampNanosecondArray = i64_values(source.as_ref())?
                .into_iter()
                .zip(due)
                .map(|(time, due)| time.map(|time| time + due.turn.start))
                .collect();
            replaced.insert(name, Arc::new(placed.with_timezone_opt(timezone)));
        }
        let suffixes: Vec<String> = due
            .iter()
            .map(|due| format!("~p{}g{}k{}", due.player, due.group, due.turn.turn))
            .collect();
        for name in ID_COLUMNS {
            let ids = strings(column(&rows, name)?.as_ref())?;
            let suffixed: StringArray = ids
                .iter()
                .zip(&suffixes)
                .map(|(id, suffix)| id.map(|id| format!("{id}{suffix}")))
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
        columns.push(Arc::new(Int64Array::from_iter_values(
            due.iter().map(|due| due.turn.turn as i64),
        )));
        fields.push(Field::new("source_session_id", DataType::Utf8, true));
        columns.push(Arc::new(sessions));
        Ok(RecordBatch::try_new(
            Arc::new(Schema::new(fields)),
            columns,
        )?)
    }
}

/// Keeps the first `count` rows of `due` and those that arrive with the last of them, and returns
/// when that is.
fn narrowed(due: &mut Vec<Due>, count: usize) -> i64 {
    let until = due[count.max(1) - 1].wall;
    due.truncate(due.partition_point(|due| due.wall <= until));
    until
}

/// The whole pool, each scanned batch copied out as it arrives.
async fn read_pool(table: &Table) -> Result<Pool> {
    let scan = table
        .scan(ScanOptions {
            row_id_column: Some(ROW_ID.to_owned()),
            read_ahead_bytes: Some(READ_AHEAD_BYTES),
            ..ScanOptions::default()
        })
        .await?;
    Pool::new(read_batches(scan).await?)
}

/// A batch's rows as `events` stores them.
///
/// Subagents' messages move to the subagents' own sessions (see `subagents`). Readers sum, filter
/// and group by values that SWE-chat keeps in JSON text, so they are copied into plain columns
/// here, once, rather than parsed by every scan: token counts into the typed columns where those
/// are null; the repo, the user's prompt and the AI title into `repo_id`, `prompt_text` and
/// `ai_title`; whether a tool result failed into `tool_failed`; the Bash category, prompt intent
/// and pushback; and the file a tool call names. A subagent's title is the description of the
/// `Task` call that started it. The JSON columns stay as they are.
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

    let types = strings(column(&rows, "type")?.as_ref())?;
    let event_names = strings(column(&rows, "event_name")?.as_ref())?;
    let tool_failed: BooleanArray = (0..count)
        .map(|i| {
            (event_names.is_valid(i) && event_names.value(i) == "tool_result").then(|| {
                content(outputs.is_valid(i).then(|| outputs.value(i)))
                    .is_some_and(|output| reports_failure(&output))
            })
        })
        .collect();
    let attribute = |key: &str| -> StringArray {
        attributes
            .iter()
            .map(|attributes| member_text(attributes.get(key)))
            .collect()
    };
    let file_paths: StringArray = (0..count)
        .map(|i| {
            (types.is_valid(i) && types.value(i) == "TOOL")
                .then(|| file_path(inputs.is_valid(i).then(|| inputs.value(i))))
                .flatten()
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
    fields.push(Field::new("tool_failed", DataType::Boolean, true));
    columns.push(Arc::new(tool_failed));
    for (name, values) in [
        ("bash_category", attribute("bash_category")),
        ("prompt_intent", attribute("prompt_intent")),
        ("prompt_pushback", attribute("prompt_pushback")),
        ("file_path", file_paths),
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
    use arrow_array::UInt64Array;
    use serde_json::json;

    use super::*;

    #[test]
    fn ingest_copies_failures_and_file_paths_as_the_scans_read_them() {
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
        assert_eq!(file_path(Some(r#"{"content": "ls -la"}"#)), None);

        assert_eq!(member_text(Some(&json!(true))).as_deref(), Some("true"));
        assert_eq!(member_text(Some(&json!(null))), None);
    }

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
    fn states_of_earlier_replays_read_without_players() {
        let lanes = json!({
            "batch_seq": 4187, "taken_at": 5_i64, "emitted_before": 4_i64, "origin": 1_i64,
            "lanes": [{"wall": 1_i64, "lanes": 195}], "session_ns": 2_430_000_000_000_i64
        });
        let state: ReplayState = serde_json::from_value(lanes).unwrap();
        assert_eq!(state.batch_seq, 4187);
        assert!(state.players.is_empty());
        let playing = ReplayState {
            players: vec![PlayerGroup {
                count: 3,
                since: 5,
                group: 0,
            }],
            next_group: 1,
            ..state
        };
        let again: ReplayState =
            serde_json::from_value(serde_json::to_value(&playing).unwrap()).unwrap();
        assert_eq!(again, playing);
    }

    #[test]
    fn fewer_players_stop_those_that_joined_last() {
        let cast = Cast::default().changed(10, 3).changed(20, 5);
        let members: Vec<(u32, i64)> = cast.members().map(|(p, g)| (p, g.since)).collect();
        assert_eq!(members, [(0, 10), (1, 10), (2, 10), (3, 20), (4, 20)]);
        let cast = cast.changed(30, 2);
        let first = PlayerGroup {
            count: 2,
            since: 10,
            group: 0,
        };
        assert_eq!(cast.groups, [first]);
        let cast = cast.changed(40, 4);
        let joined = PlayerGroup {
            count: 2,
            since: 40,
            group: 2,
        };
        assert_eq!(cast.groups, [first, joined]);
        assert_eq!(cast.shifted(5).groups[1].since, 45);
    }

    const S: i64 = 1_000_000_000;

    /// A pool of sessions with rows at these seconds since their first event, as a partitioned
    /// scan may return it: in two batches, the second first.
    fn pool(sessions: &[&[i64]]) -> Pool {
        let (mut pool_sessions, mut times, mut ids) = (vec![], vec![], vec![]);
        for (session, seconds) in sessions.iter().enumerate() {
            for second in *seconds {
                let id = ids.len() as u64;
                pool_sessions.push(session as i64);
                times.push(second * S);
                ids.push(id);
            }
        }
        let schema = Arc::new(Schema::new(vec![
            Field::new(POOL_SESSION, DataType::Int64, false),
            Field::new(
                "observed_time",
                DataType::Timestamp(TimeUnit::Nanosecond, None),
                true,
            ),
            Field::new(ROW_ID, DataType::UInt64, false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(pool_sessions)),
                Arc::new(TimestampNanosecondArray::from(times)),
                Arc::new(UInt64Array::from(ids)),
            ],
        )
        .unwrap();
        let half = batch.num_rows() / 2;
        Pool::new(vec![
            batch.slice(half, batch.num_rows() - half),
            batch.slice(0, half),
        ])
        .unwrap()
    }

    fn replay() -> Replay {
        Replay {
            pool: pool(&[&[0, 3, 7, 7, 20], &[0, 1, 2], &[0, 15, 16, 16]]),
            spawns: Spawns::default(),
            timings: BatchTimings::default(),
            interval_ns: 10 * S,
            run: None,
        }
    }

    type Emitted = (i64, u32, u64, u64, (usize, usize));

    /// The rows due up to `until`, which then count as emitted.
    fn emit(replay: &mut Replay, until: i64) -> Vec<Emitted> {
        let run = replay.run.as_ref().unwrap();
        let rows = replay
            .due(run, run.emitted_before, until)
            .iter()
            .map(|due| (due.wall, due.player, due.group, due.turn.turn, due.row))
            .collect();
        replay.emitted(until);
        rows
    }

    #[test]
    fn a_pool_orders_each_sessions_rows_by_arrival() {
        let pool = replay().pool;
        let observed: Vec<&[i64]> = pool
            .sessions
            .iter()
            .map(|s| s.observed.as_slice())
            .collect();
        assert_eq!(
            observed,
            [
                &[0, 3 * S, 7 * S, 7 * S, 20 * S][..],
                &[0, S, 2 * S],
                &[0, 15 * S, 16 * S, 16 * S]
            ]
        );
        assert_eq!(pool.sessions[0].length_ns, 20 * S);
        // The rows of the second batch (rows 6 on) come first.
        assert_eq!(pool.sessions[0].rows[0], (1, 0));
    }

    #[test]
    fn batches_split_the_replay_without_gaps_or_repeats() {
        let mut whole = replay();
        whole.start(None, 4, 100 * S, false);
        let expected = emit(&mut whole, 300 * S);
        assert!(expected.windows(2).all(|pair| pair[0].0 <= pair[1].0));

        let mut stepped = replay();
        stepped.start(None, 4, 100 * S, false);
        let mut rows = Vec::new();
        for until in (107..300).step_by(7).chain([300]) {
            rows.extend(emit(&mut stepped, until * S));
        }
        assert_eq!(rows, expected);

        // A replay resumed from a batch's state emits the rest.
        let mut first = replay();
        first.start(None, 4, 100 * S, false);
        let mut rows = emit(&mut first, 150 * S);
        let run = first.run.as_ref().unwrap();
        let state = ReplayState {
            batch_seq: 0,
            taken_at: 150 * S,
            emitted_before: run.emitted_before,
            players: run.cast.groups.clone(),
            next_group: run.cast.next_group,
            fold: None,
        };
        let mut resumed = replay();
        resumed.start(Some(&state), 4, 150 * S, false);
        rows.extend(emit(&mut resumed, 300 * S));
        assert_eq!(rows, expected);
    }

    #[test]
    fn a_replay_behind_the_clock_catches_up_an_interval_at_a_time() {
        for players in [1, 40] {
            let mut whole = replay();
            whole.start(None, players, 100 * S, false);
            let expected = emit(&mut whole, 300 * S);

            let mut behind = replay();
            behind.start(None, players, 100 * S, false);
            let mut rows = Vec::new();
            while let Some((due, until)) = behind.next_due(300 * S, 7) {
                // A batch spans less than an interval, however far behind the replay is.
                assert!(until - due[0].wall < behind.interval_ns);
                // Past the cap only rows that arrive with the last one it keeps.
                assert!(due.iter().skip(7).all(|due| due.wall == until));
                rows.extend(
                    due.iter()
                        .map(|due| (due.wall, due.player, due.group, due.turn.turn, due.row)),
                );
                behind.emitted(until);
            }
            assert_eq!(rows, expected);
        }
    }

    #[test]
    fn players_join_mid_session_and_play_sessions_back_to_back() {
        let mut replay = replay();
        replay.start(None, 50, 100 * S, false);
        let rows = emit(&mut replay, 400 * S);
        assert!(rows.iter().all(|row| row.0 > 100 * S));
        let pool = &replay.pool;
        let group = replay.run.as_ref().unwrap().cast.groups[0];
        for player in 0..50 {
            let first = pool.first_turn(player, &group);
            assert!(first.start <= 100 * S && 100 * S <= pool.end(&first));
            let second = pool.next_turn(player, group.group, &first);
            assert_eq!((second.turn, second.start), (1, pool.end(&first)));
            let played: Vec<u64> = rows
                .iter()
                .filter(|row| row.1 == player)
                .map(|row| row.3)
                .collect();
            assert!(played.windows(2).all(|pair| pair[0] <= pair[1]));
        }
        // Joining at random points of random sessions, players do not move in step.
        let starts: std::collections::HashSet<i64> = replay
            .run
            .as_ref()
            .unwrap()
            .turns
            .iter()
            .map(|turn| turn.start)
            .collect();
        assert!(starts.len() > 10);
    }
}
