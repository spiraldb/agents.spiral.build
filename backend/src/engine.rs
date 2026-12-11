//! The replay: SWE-chat as a live fleet of coding agents, as many sessions at once as asked for,
//! each exporting its OpenTelemetry logs as the agent does (see `clients`).
//!
//! `replay_pool` holds SWE-chat sessions of similar size and length, every timestamp the time
//! since its session's first event (see `build_pool.py`). The replay reads it once, turns each
//! session into the exports its agent sends, and plays them with players: while the replay runs
//! `n` players, players `0..n` each play one pool session after another, back to back, at their
//! original pace. Which sessions a player plays, and how far into the first it joins, follow from
//! a hash of the run, the player and the group it joined with, so players that join together play
//! different sessions from random points of them, and the replay carries the steady load of `n`
//! sessions from the start. A smaller count stops the players that joined last at once; a larger
//! one adds a group that joins then.
//!
//! Each session a player plays is a new session: its IDs get a `~<run>p<player>g<group>k<turn>`
//! suffix, where the run is new each time the replay starts, so no two runs share a session.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use arrow_array::{Array, ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow_cast::cast;
use arrow_schema::{DataType, Field, Schema};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use rand::Rng as _;
use serde_json::{Map, Value};
use spiral::{Client, ScanOptions, Table};
use std::sync::Arc;

use crate::arrow_util::{cast_to, column, i64_values, read_batches, strings, without};
use crate::clients::{Export, Process, SessionExports, exports_of, gather};
use crate::events::from_observations;
use crate::platform::{BRANCH, POOL};
use crate::subagents::{Children, Spawns, as_child_sessions};

const ROW_ID: &str = "_row_id";
/// The pool session a row belongs to, numbered from 0.
const POOL_SESSION: &str = "pool_session";
/// What the scans that read the pool buffer ahead of the batch they deliver, not the SDK's
/// default gibibyte.
const READ_AHEAD_BYTES: u64 = 64 << 20;
/// Salts the hash that places a player in its first session.
const ENTRY_SALT: u64 = 0x5EED_0FE2_7E00_0000;
/// How many base-36 digits of the run's salt name it in session IDs.
const RUN_DIGITS: usize = 5;
/// Begins the suffix a player gives a pool session's IDs.
const PLAYED: char = '~';

/// The pool session a played session's ID names, if it is one.
pub fn played_from(session_id: &str) -> Option<&str> {
    session_id.split_once(PLAYED).map(|(pool, _)| pool)
}

pub fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or_default()
}

/// `count` players that joined the replay together at wall time `since`. `group` numbers the
/// groups in the order they joined, so that a player's sessions differ from those of the player of
/// that number before it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PlayerGroup {
    count: u32,
    since: i64,
    group: u64,
}

/// The pool's sessions as their agents export them.
struct Pool {
    sessions: Vec<SessionExports>,
}

/// What the pool holds, and the exports a playing session sends per second on average.
pub struct PoolSize {
    pub sessions: usize,
    pub exports: usize,
    pub records: usize,
    pub exports_per_session_second: f64,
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
    fn new(sessions: Vec<SessionExports>) -> Result<Self> {
        if sessions.is_empty() {
            bail!("{POOL} holds no session the replay plays; build it with backend/build_pool.py");
        }
        Ok(Self { sessions })
    }

    fn size(&self) -> PoolSize {
        let exports: usize = self.sessions.iter().map(|s| s.exports.len()).sum();
        let records = self
            .sessions
            .iter()
            .flat_map(|s| &s.exports)
            .map(Export::records)
            .sum();
        let seconds: f64 = self.sessions.iter().map(|s| s.length_ns as f64 / 1e9).sum();
        PoolSize {
            sessions: self.sessions.len(),
            exports,
            records,
            exports_per_session_second: exports as f64 / seconds.max(1.0),
        }
    }

    fn end(&self, turn: &Turn) -> i64 {
        turn.start + self.sessions[turn.session].length_ns
    }

    /// The session player `player` of `group` plays first: one at random, which it joins at a
    /// random point when the group joins.
    fn first_turn(&self, salt: u64, player: u32, group: &PlayerGroup) -> Turn {
        let seed = seed(salt, player, group.group);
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
    fn next_turn(&self, salt: u64, player: u32, group: u64, turn: &Turn) -> Turn {
        let next = turn.turn + 1;
        Turn {
            turn: next,
            session: self.pick(seed(salt, player, group), next),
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

fn seed(salt: u64, player: u32, group: u64) -> u64 {
    mix(mix(group ^ salt) ^ u64::from(player))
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

/// A running replay: its salt, who plays, and how far it has played.
struct Run {
    /// Seeds the players' choices and names the run in its session IDs.
    salt: u64,
    cast: Cast,
    played_before: i64,
    /// Each player's first session that holds exports after `played_before`, in player order.
    turns: Vec<Turn>,
}

impl Run {
    /// The run's name in session IDs: a few base-36 digits of its salt.
    fn name(&self) -> String {
        let mut salt = self.salt;
        (0..RUN_DIGITS)
            .map(|_| {
                let digit = (salt % 36) as u32;
                salt /= 36;
                char::from_digit(digit, 36).unwrap_or('0')
            })
            .collect()
    }
}

/// An export a player reaches: when, in which of its sessions, and which export of the session.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Due {
    pub wall: i64,
    player: u32,
    group: u64,
    turn: Turn,
    export: usize,
}

pub struct Replay {
    pool: Pool,
    run: Option<Run>,
}

impl Replay {
    pub async fn open(client: &Client, project: &str) -> Result<Self> {
        let head = client.project(project)?.branch(BRANCH).await?;
        let table = head
            .table(POOL)
            .await
            .with_context(|| format!("{POOL}; build it with backend/build_pool.py"))?;
        let spawns = Spawns::read(&table)
            .await
            .context("the Task calls of the pool")?;
        Ok(Self {
            pool: read_pool(&table, &spawns).await?,
            run: None,
        })
    }

    pub fn pool_size(&self) -> PoolSize {
        self.pool.size()
    }

    /// The pool's sessions as their agents export them.
    pub fn sessions(&self) -> &[SessionExports] {
        &self.pool.sessions
    }

    /// The players playing, or None when the replay is stopped.
    pub fn players(&self) -> Option<u32> {
        self.run.as_ref().map(|run| run.cast.players())
    }

    /// `players` play from `now_ns` on: a stopped replay starts a new run, a running one adds or
    /// stops players.
    pub fn play(&mut self, players: u32, now_ns: i64) {
        let run = self.run.take().unwrap_or_else(|| Run {
            salt: rand::rng().random(),
            cast: Cast::default(),
            played_before: now_ns,
            turns: Vec::new(),
        });
        let cast = run.cast.changed(now_ns, players);
        let pool = &self.pool;
        let turns = cast
            .members()
            .map(|(player, group)| {
                let mut turn = pool.first_turn(run.salt, player, group);
                while pool.end(&turn) <= run.played_before {
                    turn = pool.next_turn(run.salt, player, group.group, &turn);
                }
                turn
            })
            .collect();
        self.run = Some(Run { cast, turns, ..run });
    }

    /// Stops every player; the next `play` starts a new run.
    pub fn stop(&mut self) {
        self.run = None;
    }

    /// The exports the players reach by `until` that they had not reached, in the order they are
    /// sent; nothing when the replay is stopped.
    pub fn take(&mut self, until: i64) -> Vec<Due> {
        let Some(run) = self.run.as_ref() else {
            return Vec::new();
        };
        let due = self.due(run, run.played_before, until);
        self.played(until);
        due
    }

    /// `due` as its player sends it, and how many records it carries.
    pub fn request(&self, due: &Due) -> (ExportLogsServiceRequest, usize) {
        let export = &self.pool.sessions[due.turn.session].exports[due.export];
        let run = self.run.as_ref().map(Run::name).unwrap_or_default();
        let suffix = format!(
            "{PLAYED}{run}p{}g{}k{}",
            due.player, due.group, due.turn.turn
        );
        (export.request(due.turn.start, &suffix), export.records())
    }

    /// The exports the players reach in `(from, until]`, in the order they are sent.
    fn due(&self, run: &Run, from: i64, until: i64) -> Vec<Due> {
        let mut due = Vec::new();
        for ((player, group), first) in run.cast.members().zip(&run.turns) {
            // A player plays only what it sends after it joined.
            let after = from.max(group.since);
            let mut turn = *first;
            while turn.start <= until {
                let exports = &self.pool.sessions[turn.session].exports;
                let begin = exports.partition_point(|e| turn.start + e.at <= after);
                let end = exports.partition_point(|e| turn.start + e.at <= until);
                due.extend((begin..end).map(|export| Due {
                    wall: turn.start + exports[export].at,
                    player,
                    group: group.group,
                    turn,
                    export,
                }));
                turn = self.pool.next_turn(run.salt, player, group.group, &turn);
            }
        }
        due.sort_unstable_by_key(|due| (due.wall, due.player, due.turn.turn, due.export));
        due
    }

    /// Every export the players reach by `until` has been played.
    fn played(&mut self, until: i64) {
        let pool = &self.pool;
        let Some(run) = self.run.as_mut() else {
            return;
        };
        run.played_before = until;
        for ((player, group), turn) in run.cast.members().zip(run.turns.iter_mut()) {
            while pool.end(turn) <= until {
                *turn = pool.next_turn(run.salt, player, group.group, turn);
            }
        }
    }
}

/// The whole pool as its agents export it. The scan is read whole, since a tool result takes its
/// name from a call that may sit in another batch; then each batch is normalized and dropped in
/// turn, and each session's events become its exports, so the raw rows, the events and the
/// exports are never all held whole at once.
async fn read_pool(table: &Table, spawns: &Spawns) -> Result<Pool> {
    let scan = table
        .scan(ScanOptions {
            row_id_column: Some(ROW_ID.to_owned()),
            read_ahead_bytes: Some(READ_AHEAD_BYTES),
            ..ScanOptions::default()
        })
        .await?;
    let batches = name_results_by_calls(read_batches(scan).await?)?;
    let Some(first) = batches.first() else {
        bail!("{POOL} is empty; build it with backend/build_pool.py");
    };
    let schema = without(&without(first, ROW_ID)?, POOL_SESSION)?.schema();
    let mut processes: Vec<Process> = Vec::new();
    for batch in batches {
        let ids = |name: &str| -> Result<Vec<i64>> {
            i64_values(column(&batch, name)?.as_ref())?
                .into_iter()
                .map(|id| id.with_context(|| format!("a row of {POOL} lacks its {name}")))
                .collect()
        };
        let sessions = ids(POOL_SESSION)?
            .into_iter()
            .map(|session| usize::try_from(session).context("a negative pool session"))
            .collect::<Result<Vec<_>>>()?;
        let row_ids = ids(ROW_ID)?;
        let rows = cast_to(&without(&without(&batch, ROW_ID)?, POOL_SESSION)?, &schema)?;
        let Children { rows, titles } = as_child_sessions(&as_sources(&rows)?, spawns)?;
        gather(
            &from_observations(&rows, &titles)?,
            &sessions,
            &row_ids,
            &mut processes,
        )?;
    }
    Pool::new(processes.into_iter().filter_map(exports_of).collect())
}

/// Pool rows with the lineage columns of rows that are their own source: pass 0, and their own
/// session as the source session.
fn as_sources(rows: &RecordBatch) -> Result<RecordBatch> {
    let schema = rows.schema();
    let mut fields: Vec<Field> = schema.fields().iter().map(|f| f.as_ref().clone()).collect();
    let mut columns = rows.columns().to_vec();
    fields.push(Field::new("replay_pass", DataType::Int64, false));
    columns.push(Arc::new(Int64Array::from(vec![0; rows.num_rows()])));
    fields.push(Field::new("source_session_id", DataType::Utf8, true));
    columns.push(Arc::new(strings(column(rows, "session_id")?.as_ref())?) as ArrayRef);
    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns,
    )?)
}

/// `batches` with each tool result named as its call. SWE-chat names a Codex result
/// `tool_result` rather than its tool, so a result takes the name of the `TOOL` row of its session
/// that shares its `correlation_id`, wherever the scan placed either row.
fn name_results_by_calls(batches: Vec<RecordBatch>) -> Result<Vec<RecordBatch>> {
    let texts = |name: &str| -> Result<Vec<StringArray>> {
        batches
            .iter()
            .map(|batch| strings(column(batch, name)?.as_ref()))
            .collect()
    };
    let (types, names, events) = (texts("type")?, texts("name")?, texts("event_name")?);
    let (sessions, calls) = (texts("session_id")?, texts("correlation_id")?);
    let key = |b: usize, r: usize| string_at(&sessions[b], r).zip(string_at(&calls[b], r));
    let mut tools: HashMap<(&str, &str), &str> = HashMap::new();
    for (b, batch) in batches.iter().enumerate() {
        for r in 0..batch.num_rows() {
            if string_at(&types[b], r) == Some("TOOL")
                && let (Some(call), Some(name)) = (key(b, r), string_at(&names[b], r))
            {
                tools.insert(call, name);
            }
        }
    }
    batches
        .iter()
        .enumerate()
        .map(|(b, batch)| {
            let mut is_renamed = false;
            let named: StringArray = (0..batch.num_rows())
                .map(|r| {
                    let own = string_at(&names[b], r);
                    let call = (string_at(&events[b], r) == Some("tool_result"))
                        .then(|| key(b, r).and_then(|call| tools.get(&call).copied()))
                        .flatten();
                    match call {
                        Some(call) if Some(call) != own => {
                            is_renamed = true;
                            Some(call)
                        }
                        _ => own,
                    }
                })
                .collect();
            if !is_renamed {
                return Ok(batch.clone());
            }
            let schema = batch.schema();
            let index = schema.index_of("name")?;
            let mut columns = batch.columns().to_vec();
            columns[index] = cast(&named, schema.field(index).data_type())?;
            Ok(RecordBatch::try_new(schema, columns)?)
        })
        .collect()
}

/// Row `i` of `array`, or none when it is null.
fn string_at(array: &StringArray, i: usize) -> Option<&str> {
    array.is_valid(i).then(|| array.value(i))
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
pub(crate) fn count_of(value: Option<&Value>) -> Option<i64> {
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
    use std::collections::HashSet;

    use serde_json::json;

    use super::*;

    const S: i64 = 1_000_000_000;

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
    }

    /// A replay of three sessions with exports at these offsets, `players` playing from `now`
    /// in a run of a fixed salt.
    fn started(players: u32, now: i64) -> Replay {
        let pool = Pool::new(vec![
            SessionExports::at(&[0, 5 * S, 10 * S, 20 * S], 20 * S),
            SessionExports::at(&[0, S, 2 * S], 2 * S),
            SessionExports::at(&[0, 15 * S, 16 * S], 16 * S),
        ])
        .unwrap();
        let mut replay = Replay {
            pool,
            run: Some(Run {
                salt: 7,
                cast: Cast::default(),
                played_before: now,
                turns: Vec::new(),
            }),
        };
        replay.play(players, now);
        replay
    }

    type Played = (i64, u32, u64, u64, usize);

    fn take(replay: &mut Replay, until: i64) -> Vec<Played> {
        replay
            .take(until)
            .iter()
            .map(|due| (due.wall, due.player, due.group, due.turn.turn, due.export))
            .collect()
    }

    #[test]
    fn a_replay_taken_in_steps_plays_each_export_once() {
        let mut whole = started(4, 100 * S);
        let expected = take(&mut whole, 300 * S);
        assert!(expected.windows(2).all(|pair| pair[0].0 <= pair[1].0));
        let mut stepped = started(4, 100 * S);
        let mut played = Vec::new();
        for until in (107..300).step_by(7).chain([300]) {
            played.extend(take(&mut stepped, until * S));
        }
        assert_eq!(played, expected);
    }

    #[test]
    fn players_join_mid_session_and_play_sessions_back_to_back() {
        let mut replay = started(50, 100 * S);
        let played = take(&mut replay, 400 * S);
        assert!(played.iter().all(|export| export.0 > 100 * S));
        let (pool, run) = (&replay.pool, replay.run.as_ref().unwrap());
        let group = run.cast.groups[0];
        for player in 0..50 {
            let first = pool.first_turn(run.salt, player, &group);
            assert!(first.start <= 100 * S && 100 * S <= pool.end(&first));
            let second = pool.next_turn(run.salt, player, group.group, &first);
            assert_eq!((second.turn, second.start), (1, pool.end(&first)));
            let turns: Vec<u64> = played
                .iter()
                .filter(|export| export.1 == player)
                .map(|export| export.3)
                .collect();
            assert!(turns.windows(2).all(|pair| pair[0] <= pair[1]));
        }
        // Joining at random points of random sessions, players do not move in step.
        let starts: HashSet<i64> = run.turns.iter().map(|turn| turn.start).collect();
        assert!(starts.len() > 10);
    }

    #[test]
    fn each_run_names_its_sessions_apart() {
        let name = |salt| {
            Run {
                salt,
                cast: Cast::default(),
                played_before: 0,
                turns: Vec::new(),
            }
            .name()
        };
        assert_eq!(name(7).len(), RUN_DIGITS);
        assert_ne!(name(7), name(8));
    }

    #[test]
    fn a_tool_result_takes_the_name_of_its_call() {
        let batch = |rows: &[[Option<&str>; 5]]| {
            let column = |i: usize| -> ArrayRef {
                Arc::new(StringArray::from_iter(rows.iter().map(|row| row[i])))
            };
            RecordBatch::try_new(
                Arc::new(Schema::new(
                    ["type", "name", "event_name", "session_id", "correlation_id"]
                        .map(|name| Field::new(name, DataType::Utf8, true))
                        .to_vec(),
                )),
                (0..5).map(column).collect(),
            )
            .unwrap()
        };
        let named = name_results_by_calls(vec![
            batch(&[[
                Some("TOOL"),
                Some("exec_command"),
                None,
                Some("s"),
                Some("c1"),
            ]]),
            batch(&[
                // Codex's result, named after its call.
                [
                    Some("EVENT"),
                    Some("tool_result"),
                    Some("tool_result"),
                    Some("s"),
                    Some("c1"),
                ],
                // The same call ID in another session names nothing here.
                [
                    Some("EVENT"),
                    Some("tool_result"),
                    Some("tool_result"),
                    Some("t"),
                    Some("c1"),
                ],
                [
                    Some("EVENT"),
                    Some("Bash"),
                    Some("tool_result"),
                    Some("s"),
                    Some("c2"),
                ],
            ]),
        ])
        .unwrap();
        let names = strings(column(&named[1], "name").unwrap().as_ref()).unwrap();
        assert_eq!(
            names.iter().collect::<Vec<_>>(),
            [Some("exec_command"), Some("tool_result"), Some("Bash")]
        );
    }
}
