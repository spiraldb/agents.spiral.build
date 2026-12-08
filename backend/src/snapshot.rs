//! The live snapshot: the last hour of the rollups, held in memory and served to every page.
//!
//! Each read of a rollup through the ScanDAL server takes seconds before its first row, and
//! adding up half an hour of `session_updates` takes a minute and more, so pages that read them
//! for themselves waited that long on every load. The backend instead reads them once, as the
//! installation, then follows each batch the roller adds, and answers `/api/live`, the Sessions
//! list and session headers from memory, to callers whose own credential opens the rollups.
//!
//! `/api/live` gets what reads of the rollups would return: it keeps each recent batch's rows
//! apart for reads that pass a cursor. A session's tally counts its rows of the whole hour held,
//! not only of the window asked for. What the snapshot cannot answer, before it holds a window
//! or after a cursor older than the batches it keeps, reads the rollups as before.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use arrow_array::RecordBatch;
use axum::http::HeaderMap;
use futures::future::try_join_all;
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use spiral::expr::{self, Expr};
use spiral::{Client, ScanOptions, Table};

use crate::arrow_util::read_all;
use crate::config::Config;
use crate::live::{Cell, RECENT_MS, activity_rows, after_batch, cells, second_since};
use crate::log;
use crate::platform::{ACTIVITY, SESSIONS, installation_client, main_head};
use crate::reads::{expression, timestamp_literal, user_table};
use crate::server::{ApiError, AppState};
use crate::sessions::{Session, Tally, active_since, tallies, tallies_where};

/// How much of the past the snapshot holds: the longest window a page shows, with room.
pub const KEEP_MS: i64 = 65 * 60_000;
/// How much of `session_updates` one read adds up: the first before the snapshot serves, then each
/// of the backfill's, newest first. At 100,000 sessions this stays within the ScanDAL server's
/// memory budget for a request, and the whole hour does not.
const FIRST_MS: i64 = 10 * 60_000;
/// The newest batches whose rows the snapshot keeps apart, for reads that pass a cursor: five
/// minutes at the replay's 10 s interval, longer than a page waits between reads.
const RECENT_BATCHES: usize = 30;
/// The most rows those batches hold together. With 100,000 sessions a batch holds about 15,000
/// session rows and comes every two seconds, so fewer batches still cover a page's wait.
const RECENT_ROWS: usize = 60_000;
/// The pause between reads of what the roller added.
pub const FOLLOW_EVERY: Duration = Duration::from_secs(2);
/// Failed reads in a row after which the snapshot reads the rollups again from the start.
pub const MAX_FAILURES: u32 = 5;
/// How long after its last read of what the roller added the snapshot still answers.
pub const CURRENT_FOR: Duration = Duration::from_secs(30);
/// How long a caller's check that they can open the rollups holds, in seconds.
const ADMIT_SECONDS: i64 = 60;
const NS_PER_MS: i64 = 1_000_000;

/// The rows of each batch after `base`: all of the rows after any cursor at or after `base`.
struct Recent<T> {
    base: i64,
    batches: BTreeMap<i64, Vec<T>>,
    rows: usize,
}

impl<T> Recent<T> {
    fn new(base: i64) -> Self {
        Self {
            base,
            batches: BTreeMap::new(),
            rows: 0,
        }
    }

    /// The rows of the batches after `cursor`, unless some of them are older than those kept.
    fn after(&self, cursor: i64) -> Option<impl Iterator<Item = &T>> {
        (cursor >= self.base).then(|| {
            self.batches
                .range(cursor.saturating_add(1)..)
                .flat_map(|(_, rows)| rows)
        })
    }

    fn add(&mut self, batch: i64, row: T) {
        self.batches.entry(batch).or_default().push(row);
        self.rows += 1;
    }

    /// Keeps the newest `RECENT_BATCHES`, and fewer while they hold over `RECENT_ROWS` rows, but
    /// always the newest one.
    fn trim(&mut self) {
        while self.batches.len() > RECENT_BATCHES
            || (self.batches.len() > 1 && self.rows > RECENT_ROWS)
        {
            if let Some((batch, rows)) = self.batches.pop_first() {
                self.base = batch;
                self.rows -= rows.len();
            }
        }
    }
}

/// `activity_by_second`: every row of the seconds from `from` (ms) on, through batch `batch`.
struct Activity {
    cells: BTreeMap<(i64, String), (i64, i64)>,
    from: i64,
    batch: i64,
    recent: Recent<Cell>,
}

/// `session_updates`: the sessions with rows from `from` (ms) on, through batch `batch`.
struct Sessions {
    tallies: HashMap<String, Tally>,
    from: i64,
    batch: i64,
    recent: Recent<Tally>,
}

impl Activity {
    fn add(&mut self, batch: i64, cell: Cell) {
        if cell.0 < self.from {
            return;
        }
        let (events, tokens) = self.cells.entry((cell.0, cell.1.clone())).or_default();
        *events += cell.2;
        *tokens += cell.3;
        self.batch = self.batch.max(batch);
        self.recent.add(batch, cell);
    }

    fn forget_before(&mut self, from: i64) {
        self.from = self.from.max(from);
        self.cells = self.cells.split_off(&(self.from, String::new()));
        self.recent.trim();
    }
}

impl Sessions {
    fn add(&mut self, row: Tally) {
        if row.last_at < self.from * NS_PER_MS {
            return;
        }
        match self.tallies.get_mut(&row.id) {
            Some(tally) => tally.add(&row),
            None => {
                self.tallies.insert(row.id.clone(), row.clone());
            }
        }
        self.batch = self.batch.max(row.batch);
        self.recent.add(row.batch, row);
    }

    fn forget_before(&mut self, from: i64) {
        self.from = self.from.max(from);
        let from = self.from * NS_PER_MS;
        self.tallies.retain(|_, tally| tally.last_at >= from);
        self.recent.trim();
    }

    /// The session `id` when the snapshot holds every row of it.
    fn whole(&self, id: &str) -> Option<&Tally> {
        self.tallies
            .get(id)
            .filter(|tally| tally.first_at >= self.from * NS_PER_MS)
    }
}

/// A session, its parent and the subagents it started, as a session's header shows them.
pub struct Family {
    pub session: Session,
    pub parent: Option<Session>,
    pub subagents: Vec<Session>,
}

/// The last hour of the rollups, and the callers whose credential lately opened them.
#[derive(Default)]
pub struct Snapshot {
    activity: RwLock<Option<Activity>>,
    sessions: RwLock<Option<Sessions>>,
    /// When the snapshot last read what the roller added.
    followed_at: Mutex<Option<Instant>>,
    /// The tables each access token opened lately, and until when, in seconds since the epoch.
    admitted: Mutex<HashMap<(String, &'static str), i64>>,
}

impl Snapshot {
    /// Whether the snapshot read what the roller added lately. It falls behind when its reads
    /// fail, or when the service runs it only while a request is open; until it catches up,
    /// pages read the rollups.
    fn is_current(&self) -> bool {
        self.followed_at
            .lock()
            .is_some_and(|at| at.elapsed() < CURRENT_FOR)
    }

    /// What `/api/live` returns for these parameters, unless the snapshot cannot answer exactly.
    pub fn live(
        &self,
        since_ms: i64,
        after_activity: i64,
        after_sessions: i64,
        now_ms: i64,
    ) -> Option<Value> {
        if !self.is_current() {
            return None;
        }
        let activity = self.activity.read();
        let activity = activity.as_ref()?;
        let (cells, newest_activity) = if after_activity < 0 {
            if since_ms < activity.from {
                return None;
            }
            let cells: Vec<Value> = activity
                .cells
                .range((since_ms, String::new())..)
                .map(|((second, kind), (events, tokens))| json!([second, kind, events, tokens]))
                .collect();
            (cells, activity.batch)
        } else {
            let mut summed: BTreeMap<(i64, &str), (i64, i64)> = BTreeMap::new();
            for (second, kind, events, tokens) in activity.recent.after(after_activity)? {
                if *second >= since_ms {
                    let cell = summed.entry((*second, kind)).or_default();
                    cell.0 += events;
                    cell.1 += tokens;
                }
            }
            let cells = summed
                .into_iter()
                .map(|((second, kind), (events, tokens))| json!([second, kind, events, tokens]))
                .collect();
            (cells, activity.batch.max(after_activity))
        };
        let sessions = self.sessions.read();
        let sessions = sessions.as_ref()?;
        let (found, newest_sessions): (Vec<Session>, i64) = if after_sessions < 0 {
            let recent = now_ms - RECENT_MS;
            if recent < sessions.from {
                return None;
            }
            let found = sessions
                .tallies
                .values()
                .filter(|tally| tally.last_at >= recent * NS_PER_MS)
                .map(Tally::session)
                .collect();
            (found, sessions.batch)
        } else {
            let mut summed: HashMap<&str, Tally> = HashMap::new();
            for row in sessions.recent.after(after_sessions)? {
                if row.last_at < since_ms.saturating_mul(NS_PER_MS) {
                    continue;
                }
                match summed.get_mut(row.id.as_str()) {
                    Some(tally) => tally.add(row),
                    None => {
                        summed.insert(&row.id, row.clone());
                    }
                }
            }
            let found = summed.values().map(Tally::session).collect();
            (found, sessions.batch.max(after_sessions))
        };
        Some(json!({
            "afterActivity": newest_activity,
            "afterSessions": newest_sessions,
            "activity": cells,
            "sessions": found.iter().map(Session::json).collect::<Vec<_>>(),
            "measuredAt": now_ms,
        }))
    }

    /// When the newest event the snapshot holds happened, in ms.
    pub fn newest_event_ms(&self) -> Option<i64> {
        let sessions = self.sessions.read();
        let newest = sessions
            .as_ref()?
            .tallies
            .values()
            .map(|t| t.last_at)
            .max()?;
        Some(newest.div_euclid(NS_PER_MS))
    }

    /// The top-level sessions that have not ended and had an event at or after `since_ms`, as
    /// `(id, first event ms, last event ms)`, unless the snapshot is behind.
    pub fn working(&self, since_ms: i64) -> Option<Vec<(String, i64, i64)>> {
        if !self.is_current() {
            return None;
        }
        let sessions = self.sessions.read();
        let since = since_ms.saturating_mul(NS_PER_MS);
        Some(
            sessions
                .as_ref()?
                .tallies
                .values()
                .filter(|tally| tally.last_at >= since && tally.is_open_top_level())
                .map(|tally| {
                    let ms = |ns: i64| ns.div_euclid(NS_PER_MS);
                    (tally.id.clone(), ms(tally.first_at), ms(tally.last_at))
                })
                .collect(),
        )
    }

    /// The sessions with rows at or after `since_ms`, unless the snapshot does not hold them all.
    pub fn sessions_since(&self, since_ms: i64) -> Option<Vec<Session>> {
        if !self.is_current() {
            return None;
        }
        let sessions = self.sessions.read();
        let sessions = sessions.as_ref().filter(|s| since_ms >= s.from)?;
        let since = since_ms.saturating_mul(NS_PER_MS);
        Some(
            sessions
                .tallies
                .values()
                .filter(|tally| tally.last_at >= since)
                .map(Tally::session)
                .collect(),
        )
    }

    /// When session `id`'s first event came, in ns, when the snapshot holds every row of it.
    pub fn first_event_at(&self, id: &str) -> Option<i64> {
        Some(self.sessions.read().as_ref()?.whole(id)?.first_at)
    }

    /// Session `id`, its parent and its subagents, when the snapshot holds every row of each.
    pub fn family(&self, id: &str) -> Option<Family> {
        if !self.is_current() {
            return None;
        }
        let sessions = self.sessions.read();
        let sessions = sessions.as_ref()?;
        let session = sessions.whole(id)?.session();
        let parent = match &session.parent {
            Some(parent) => Some(sessions.whole(parent)?.session()),
            None => None,
        };
        let prefix = format!("{id}:");
        let mut subagents: Vec<Session> = sessions
            .tallies
            .values()
            .filter(|tally| tally.id.starts_with(&prefix))
            .map(Tally::session)
            .filter(|s| s.parent.as_deref() == Some(id))
            .collect();
        subagents.sort_unstable_by_key(|s| s.first_at);
        Some(Family {
            session,
            parent,
            subagents,
        })
    }

    fn cursors(&self) -> Option<(i64, i64)> {
        let activity = self.activity.read().as_ref()?.batch;
        let sessions = self.sessions.read().as_ref()?.batch;
        Some((activity, sessions))
    }

    /// Starts over from a first read: the activity since `activity_from` and the sessions with
    /// rows since `sessions_from`, each through its newest batch.
    fn load(
        &self,
        activity: Vec<(i64, Cell)>,
        activity_from: i64,
        sessions: Vec<Tally>,
        sessions_from: i64,
    ) -> i64 {
        let activity_batch = activity.iter().map(|(batch, _)| *batch).max().unwrap_or(-1);
        let mut loaded = Activity {
            cells: BTreeMap::new(),
            from: activity_from,
            batch: activity_batch,
            recent: Recent::new(activity_batch),
        };
        for (_, (second, kind, events, tokens)) in activity {
            if second >= activity_from {
                let cell = loaded.cells.entry((second, kind)).or_default();
                cell.0 += events;
                cell.1 += tokens;
            }
        }
        // When no session was active in the first read's window, as while the replay runs more
        // than FIRST_MS behind, follow from the hour's newest batch: the backfill adds the hour's
        // rows through it, where following from the start would read them all at once.
        let session_batch = sessions
            .iter()
            .map(|t| t.batch)
            .max()
            .unwrap_or(activity_batch);
        *self.activity.write() = Some(loaded);
        *self.sessions.write() = Some(Sessions {
            tallies: sessions.into_iter().map(|t| (t.id.clone(), t)).collect(),
            from: sessions_from,
            batch: session_batch,
            recent: Recent::new(session_batch),
        });
        *self.followed_at.lock() = Some(Instant::now());
        session_batch
    }

    /// Adds the sessions' rows older than those of the first read, so it holds them from `from`.
    fn backfill(&self, older: Vec<Tally>, from: i64) {
        let mut sessions = self.sessions.write();
        let Some(sessions) = sessions.as_mut() else {
            return;
        };
        let since = from * NS_PER_MS;
        for row in older.into_iter().filter(|row| row.last_at >= since) {
            match sessions.tallies.get_mut(&row.id) {
                Some(tally) => tally.add(&row),
                None => {
                    sessions.tallies.insert(row.id.clone(), row);
                }
            }
        }
        sessions.from = sessions.from.min(from);
    }

    /// Adds the rows of the batches the roller added, and forgets what is older than the hour.
    fn follow(&self, activity: Vec<(i64, Cell)>, sessions: Vec<Tally>, now_ms: i64) {
        let from = now_ms - KEEP_MS;
        if let Some(held) = self.activity.write().as_mut() {
            for (batch, cell) in activity {
                held.add(batch, cell);
            }
            held.forget_before(from);
        }
        if let Some(held) = self.sessions.write().as_mut() {
            for row in sessions {
                held.add(row);
            }
            held.forget_before(from);
        }
        *self.followed_at.lock() = Some(Instant::now());
    }
}

/// Lets the caller read what the backend holds of `tables` when their own credential opens each
/// of them, as a read of the tables would check; each check holds for a minute.
pub async fn admit(
    state: &AppState,
    headers: &HeaderMap,
    tables: &[&'static str],
) -> Result<(), ApiError> {
    let caller = state.auth.caller(headers)?;
    let now = chrono::Utc::now().timestamp();
    let unchecked: Vec<&'static str> = {
        let admitted = state.snapshot.admitted.lock();
        tables
            .iter()
            .copied()
            .filter(|&table| {
                admitted
                    .get(&(caller.token.clone(), table))
                    .is_none_or(|until| *until <= now)
            })
            .collect()
    };
    if unchecked.is_empty() {
        return Ok(());
    }
    try_join_all(
        unchecked
            .iter()
            .map(|table| user_table(state, headers, &state.config.platform.project, table)),
    )
    .await?;
    let until = (now + ADMIT_SECONDS).min(caller.expires);
    let mut admitted = state.snapshot.admitted.lock();
    admitted.retain(|_, until| *until > now);
    for table in unchecked {
        admitted.insert((caller.token.clone(), table), until);
    }
    Ok(())
}

/// Keeps `snapshot` as the installation, reading the rollups from the start again after errors.
pub async fn keep(snapshot: Arc<Snapshot>, config: Arc<Config>) {
    loop {
        if let Err(error) = keep_once(&snapshot, &config).await {
            let message: String = format!("{error:#}").chars().take(300).collect();
            log!("snapshot: {message}");
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

async fn keep_once(snapshot: &Snapshot, config: &Config) -> Result<()> {
    let client = installation_client(&config.platform).await?;
    let project = config.platform.project.as_str();
    let started = Instant::now();
    let now = now_ms();
    let (keep_from, first_from) = (now - KEEP_MS, now - FIRST_MS);
    let (activity_table, session_table) = rollups(&client, project).await?;
    let (activity, recent) = tokio::try_join!(
        activity_rows(&activity_table, -1, keep_from),
        tallies_where(&session_table, active_since(first_from)?),
    )?;
    let sessions = recent.len();
    let first_batch = snapshot.load(cells(&activity)?, keep_from, recent, first_from);
    log!(
        "snapshot: serving {sessions} sessions after {:.1} s",
        started.elapsed().as_secs_f64()
    );
    let backfill = async {
        // The rows of the hour before the first read's, through the batches it took, a slice at a
        // time: each slice's tallies add to those held as the aggregate would add the rows.
        let (mut until, mut count) = (first_from, 0);
        while until > keep_from {
            let from = (until - FIRST_MS).max(keep_from);
            let older = tallies_where(
                &session_table,
                expr::and(
                    expr::lt_eq(expr::col("batch_seq"), expr::lit(first_batch)),
                    expr::and(
                        active_since(from)?,
                        expr::lt(expr::col("last_at"), timestamp_literal(until * NS_PER_MS)?),
                    ),
                ),
            )
            .await?;
            count += older.len();
            snapshot.backfill(older, from);
            until = from;
        }
        log!(
            "snapshot: holds the hour after {:.1} s ({count} older session tallies)",
            started.elapsed().as_secs_f64()
        );
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(backfill, follow(snapshot, &client, project))?;
    Ok(())
}

/// Reads what the roller adds, back to back, until reads fail `MAX_FAILURES` times in a row.
async fn follow(snapshot: &Snapshot, client: &Client, project: &str) -> Result<()> {
    let mut failures = 0;
    loop {
        tokio::time::sleep(FOLLOW_EVERY).await;
        match follow_once(snapshot, client, project).await {
            Ok(()) => failures = 0,
            Err(error) if failures + 1 < MAX_FAILURES => {
                failures += 1;
                let message: String = format!("{error:#}").chars().take(300).collect();
                log!("snapshot: a read failed ({failures}/{MAX_FAILURES}): {message}");
            }
            Err(error) => return Err(error),
        }
    }
}

async fn follow_once(snapshot: &Snapshot, client: &Client, project: &str) -> Result<()> {
    let (after_activity, after_sessions) = snapshot
        .cursors()
        .ok_or_else(|| anyhow!("the snapshot holds nothing to follow"))?;
    let keep_from = now_ms() - KEEP_MS;
    let (activity_table, session_table) = rollups(client, project).await?;
    let (activity, sessions) = tokio::try_join!(
        rows(
            &activity_table,
            expr::and(after_batch(after_activity), second_since(keep_from)?),
        ),
        rows(
            &session_table,
            expr::and(after_batch(after_sessions), active_since(keep_from)?),
        ),
    )?;
    snapshot.follow(cells(&activity)?, tallies(&sessions)?, now_ms());
    Ok(())
}

/// The rollup tables at the head of `main`.
async fn rollups(client: &Client, project: &str) -> Result<(Table, Table)> {
    let head = main_head(client, project).await?;
    Ok(tokio::try_join!(
        head.table(ACTIVITY),
        head.table(SESSIONS)
    )?)
}

async fn rows(table: &Table, filter: Expr) -> Result<RecordBatch> {
    let scan = table
        .scan(ScanOptions {
            filter: Some(expression(filter)?),
            ..ScanOptions::default()
        })
        .await?;
    read_all(scan).await
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 10 * 60 * 60_000;

    fn cell(second: i64, events: i64) -> Cell {
        (second, "tool".to_owned(), events, 0)
    }

    fn ids(found: &Value) -> Vec<(String, i64)> {
        let mut ids: Vec<(String, i64)> = found["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["id"].as_str().unwrap().to_owned(),
                    s["events"].as_i64().unwrap(),
                )
            })
            .collect();
        ids.sort();
        ids
    }

    /// A snapshot loaded through batch 10, which then followed batches 11 and 12.
    fn followed() -> Snapshot {
        let snapshot = Snapshot::default();
        snapshot.load(
            vec![(10, cell(NOW - 60_000, 5))],
            NOW - KEEP_MS,
            vec![Tally::row("a", 10, NOW - 60_000, 5)],
            NOW - FIRST_MS,
        );
        snapshot.follow(
            vec![(11, cell(NOW - 30_000, 2)), (12, cell(NOW - 10_000, 1))],
            vec![
                Tally::row("a", 11, NOW - 30_000, 2),
                Tally::row("b", 12, NOW - 10_000, 1),
            ],
            NOW,
        );
        snapshot
    }

    #[test]
    fn a_first_read_takes_everything_held() {
        let found = followed().live(NOW - 30 * 60_000, -1, -1, NOW).unwrap();
        assert_eq!(ids(&found), [("a".to_owned(), 7), ("b".to_owned(), 1)]);
        assert_eq!(found["activity"].as_array().unwrap().len(), 3);
        assert_eq!(
            (
                found["afterActivity"].as_i64(),
                found["afterSessions"].as_i64()
            ),
            (Some(12), Some(12))
        );
    }

    #[test]
    fn a_read_after_a_cursor_takes_the_batches_after_it() {
        let found = followed().live(NOW - 30 * 60_000, 11, 11, NOW).unwrap();
        assert_eq!(ids(&found), [("b".to_owned(), 1)]);
        assert_eq!(found["activity"], json!([[NOW - 10_000, "tool", 1, 0]]));
        let caught_up = followed().live(NOW - 30 * 60_000, 12, 12, NOW).unwrap();
        assert_eq!(ids(&caught_up), []);
        assert_eq!(caught_up["afterSessions"].as_i64(), Some(12));
    }

    #[test]
    fn a_first_read_without_recent_sessions_follows_from_the_hours_newest_batch() {
        let snapshot = Snapshot::default();
        // The replay runs behind: the hour holds activity through batch 7000, no recent session.
        let first_batch = snapshot.load(
            vec![(7000, cell(NOW - 30 * 60_000, 5))],
            NOW - KEEP_MS,
            Vec::new(),
            NOW - FIRST_MS,
        );
        assert_eq!(first_batch, 7000);
        assert_eq!(snapshot.cursors(), Some((7000, 7000)));
    }

    #[test]
    fn a_cursor_before_the_kept_batches_reads_the_rollups() {
        assert!(followed().live(NOW - 30 * 60_000, 9, 9, NOW).is_none());
        // The Sessions list's window is held only once the backfill reaches it.
        assert!(followed().sessions_since(NOW - 30 * 60_000).is_none());
        assert!(followed().sessions_since(NOW - 5 * 60_000).is_some());
    }
}
