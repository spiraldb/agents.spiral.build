//! The newest sessions, event by event: the sessions the Live page's lanes follow, with every
//! event of each and of the subagents they start, held in memory.
//!
//! Each viewer used to pick its own sessions and read their events from `observations_live`:
//! about 10 s for the first read and 8 s for each later one, and every change of the set read all
//! of them again, so the lanes started empty and blanked about once a minute. The backend instead
//! picks them for every viewer from the session snapshot, reads a newly picked session's events
//! before it shows it, and then reads every followed session's new events as they arrive.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use arrow_array::{Array, RecordBatch, StringArray};
use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use parking_lot::{Mutex, RwLock};
use serde_json::{Map, Value, json};
use spiral::expr;
use spiral::{Client, ScanOptions, Table};

use crate::arrow_util::{column, i64_values, read_all, row_ids, strings};
use crate::config::Config;
use crate::log;
use crate::platform::{LIVE, SESSIONS, installation_client, main_head};
use crate::reads::{ROW_ID, expression, newest_row, observed_since};
use crate::server::{ApiError, AppState, query_int};
use crate::sessions::session_and_subagents;
use crate::snapshot::{CURRENT_FOR, FOLLOW_EVERY, KEEP_MS, MAX_FAILURES, Snapshot, admit};

/// The sessions the lanes follow at once.
const FOLLOWED: usize = 14;
/// A followed session with no event for this long gives up its lane.
const QUIET_MS: i64 = 2 * 60_000;
/// A session is picked only once it started this long ago: the page trails the clock by a minute
/// or two, so it has shown the session's start.
const STARTED_BEFORE_MS: i64 = 2 * 60_000;
const NS_PER_MS: i64 = 1_000_000;

/// One event of a followed session or of a subagent it started.
#[derive(Clone, Debug, PartialEq)]
struct Event {
    row_id: u64,
    session_id: String,
    at_ms: i64,
    kind: String,
    name: String,
    turn: Option<String>,
}

/// The followed sessions, newest pick last, and their events through row `cursor`.
struct Held {
    ids: Vec<String>,
    events: Vec<Event>,
    cursor: Option<u64>,
}

/// The sessions every viewer's lanes follow, and their events.
#[derive(Default)]
pub struct FollowedSessions {
    held: RwLock<Option<Held>>,
    /// When the events were last brought up to date.
    followed_at: Mutex<Option<Instant>>,
}

impl FollowedSessions {
    /// The followed sessions and their events observed from `since_ms` on, as
    /// `/api/live/followed` returns them; none while they are not current.
    fn json(&self, since_ms: i64) -> Option<Value> {
        let current = self
            .followed_at
            .lock()
            .is_some_and(|at| at.elapsed() < CURRENT_FOR);
        if !current {
            return None;
        }
        let held = self.held.read();
        let held = held.as_ref()?;
        let shown: Vec<&Event> = held.events.iter().filter(|e| e.at_ms >= since_ms).collect();
        let mut columns = Map::new();
        columns.insert(
            ROW_ID.to_owned(),
            json!(shown.iter().map(|e| e.row_id).collect::<Vec<_>>()),
        );
        columns.insert(
            "session_id".to_owned(),
            json!(shown.iter().map(|e| &e.session_id).collect::<Vec<_>>()),
        );
        columns.insert(
            "observed_time".to_owned(),
            json!(shown.iter().map(|e| e.at_ms).collect::<Vec<_>>()),
        );
        columns.insert(
            "type".to_owned(),
            json!(shown.iter().map(|e| &e.kind).collect::<Vec<_>>()),
        );
        columns.insert(
            "name".to_owned(),
            json!(shown.iter().map(|e| &e.name).collect::<Vec<_>>()),
        );
        columns.insert(
            "event_name".to_owned(),
            json!(shown.iter().map(|e| &e.turn).collect::<Vec<_>>()),
        );
        Some(json!({ "ids": held.ids, "events": columns }))
    }

    fn current(&self) -> (Vec<String>, Option<u64>) {
        self.held
            .read()
            .as_ref()
            .map_or((Vec::new(), None), |held| (held.ids.clone(), held.cursor))
    }

    /// Follows `ids` from now on with the events read through row `cursor`, keeping the events
    /// already held of sessions still followed, as far back as `from_ms`.
    fn publish(&self, ids: Vec<String>, read: Vec<Event>, cursor: Option<u64>, from_ms: i64) {
        let mut held = self.held.write();
        let mut events = held.take().map(|held| held.events).unwrap_or_default();
        events.extend(read);
        events.retain(|e| e.at_ms >= from_ms && ids.iter().any(|id| belongs(&e.session_id, id)));
        events.sort_unstable_by_key(|e| e.row_id);
        events.dedup_by_key(|e| e.row_id);
        *held = Some(Held {
            ids,
            events,
            cursor,
        });
        *self.followed_at.lock() = Some(Instant::now());
    }
}

/// Whether `session` is session `id` or a subagent it started, whose ID extends its own.
fn belongs(session: &str, id: &str) -> bool {
    session
        .strip_prefix(id)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

/// Up to FOLLOWED sessions of `working` (`(id, first ms, last ms)`): those of `followed` still
/// working, in place, then the newest to start that started by `started_by_ms`.
fn choose(working: &[(String, i64, i64)], followed: &[String], started_by_ms: i64) -> Vec<String> {
    let working_ids: HashSet<&str> = working.iter().map(|(id, _, _)| id.as_str()).collect();
    let mut ids: Vec<String> = followed
        .iter()
        .filter(|id| working_ids.contains(id.as_str()))
        .take(FOLLOWED)
        .cloned()
        .collect();
    let mut newest: Vec<&(String, i64, i64)> = working
        .iter()
        .filter(|(id, first, _)| *first <= started_by_ms && !ids.contains(id))
        .collect();
    newest.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let free = FOLLOWED - ids.len();
    ids.extend(newest.into_iter().take(free).map(|(id, _, _)| id.clone()));
    ids
}

/// `GET /api/live/followed?since_ms=`: the sessions the lanes follow, and their events and their
/// subagents' observed from `since_ms` on; no sessions while the backend has not read them yet.
pub async fn followed(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let since_ms = query_int(&query, "since_ms", 0)?;
    admit(&state, &headers, &[LIVE, SESSIONS]).await?;
    Ok(Json(
        state
            .followed
            .json(since_ms)
            .unwrap_or_else(|| json!({ "ids": [], "events": null })),
    ))
}

/// Keeps `followed` as the installation, picking the sessions from `snapshot`.
pub async fn keep(followed: Arc<FollowedSessions>, snapshot: Arc<Snapshot>, config: Arc<Config>) {
    loop {
        if let Err(error) = keep_once(&followed, &snapshot, &config).await {
            let message: String = format!("{error:#}").chars().take(300).collect();
            log!("followed sessions: {message}");
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

async fn keep_once(
    followed: &FollowedSessions,
    snapshot: &Snapshot,
    config: &Config,
) -> Result<()> {
    let client = installation_client(&config.platform).await?;
    let project = config.platform.project.as_str();
    let mut failures = 0;
    loop {
        match follow_once(followed, snapshot, &client, project).await {
            Ok(()) => failures = 0,
            Err(error) if failures + 1 < MAX_FAILURES => {
                failures += 1;
                let message: String = format!("{error:#}").chars().take(300).collect();
                log!("followed sessions: a read failed ({failures}/{MAX_FAILURES}): {message}");
            }
            Err(error) => return Err(error),
        }
        tokio::time::sleep(FOLLOW_EVERY).await;
    }
}

/// Picks the sessions to follow, reads the events of those newly picked and the new events of
/// those kept, and publishes both at once, so no lane shows without its events.
async fn follow_once(
    followed: &FollowedSessions,
    snapshot: &Snapshot,
    client: &Client,
    project: &str,
) -> Result<()> {
    let now = chrono::Utc::now().timestamp_millis();
    // Until the snapshot is current there is nothing to pick from.
    let Some(working) = snapshot.working(now - QUIET_MS) else {
        return Ok(());
    };
    let (current, cursor) = followed.current();
    let ids = choose(&working, &current, now - STARTED_BEFORE_MS);
    let (picked, kept): (Vec<String>, Vec<String>) =
        ids.iter().cloned().partition(|id| !current.contains(id));
    let from = now - KEEP_MS;
    let table = main_head(client, project).await?.table(LIVE).await?;
    let start = cursor.map_or(0, |c| c + 1);
    let newest = newest_row(&table, start, from).await?;
    let through = newest.or(cursor);
    let (history, latest) = tokio::try_join!(
        async {
            match through {
                Some(through) if !picked.is_empty() => {
                    events_of(&table, &picked, 0..through + 1, from).await
                }
                _ => Ok(Vec::new()),
            }
        },
        async {
            match newest {
                Some(newest) if cursor.is_some() && !kept.is_empty() => {
                    events_of(&table, &kept, start..newest + 1, from).await
                }
                _ => Ok(Vec::new()),
            }
        },
    )?;
    let mut read = history;
    read.extend(latest);
    followed.publish(ids, read, through, from);
    Ok(())
}

/// The events of sessions `ids` and their subagents in rows `rows` observed from `since_ms` on.
async fn events_of(
    table: &Table,
    ids: &[String],
    rows: Range<u64>,
    since_ms: i64,
) -> Result<Vec<Event>> {
    let Some(sessions) = ids
        .iter()
        .map(|id| session_and_subagents(id))
        .reduce(expr::or)
    else {
        return Ok(Vec::new());
    };
    let scan = table
        .scan(ScanOptions {
            columns: Some(
                ["session_id", "observed_time", "type", "name", "event_name"]
                    .map(str::to_owned)
                    .to_vec(),
            ),
            filter: Some(expression(expr::and(observed_since(since_ms)?, sessions))?),
            row_ids: row_ids(rows),
            row_id_column: Some(ROW_ID.to_owned()),
            ..ScanOptions::default()
        })
        .await?;
    events(&read_all(scan).await?)
}

fn events(rows: &RecordBatch) -> Result<Vec<Event>> {
    let row_ids = i64_values(column(rows, ROW_ID)?.as_ref())?;
    let sessions = strings(column(rows, "session_id")?.as_ref())?;
    let times = i64_values(column(rows, "observed_time")?.as_ref())?;
    let kinds = strings(column(rows, "type")?.as_ref())?;
    let names = strings(column(rows, "name")?.as_ref())?;
    let turns = strings(column(rows, "event_name")?.as_ref())?;
    let text = |array: &StringArray, i: usize| array.is_valid(i).then(|| array.value(i).to_owned());
    Ok((0..rows.num_rows())
        .filter_map(|i| {
            Some(Event {
                row_id: u64::try_from(row_ids[i]?).ok()?,
                session_id: text(&sessions, i)?,
                at_ms: times[i]?.div_euclid(NS_PER_MS),
                kind: text(&kinds, i).unwrap_or_default(),
                name: text(&names, i).unwrap_or_default(),
                turn: text(&turns, i),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn working(sessions: &[(&str, i64)]) -> Vec<(String, i64, i64)> {
        sessions
            .iter()
            .map(|(id, first)| ((*id).to_owned(), *first, first + 1))
            .collect()
    }

    #[test]
    fn followed_sessions_keep_their_place_and_the_newest_fill_the_rest() {
        let working = working(&[("a", 10), ("b", 20), ("c", 30), ("late", 1_000)]);
        let followed = ["b".to_owned(), "gone".to_owned()];
        // "late" started after the cutoff, so the page has not shown its start yet.
        assert_eq!(choose(&working, &followed, 100), ["b", "c", "a"]);
    }

    #[test]
    fn a_subagent_belongs_to_the_session_that_started_it() {
        assert!(belongs("s1", "s1"));
        assert!(belongs("s1:task-2", "s1"));
        assert!(!belongs("s10", "s1"));
    }

    #[test]
    fn publishing_keeps_followed_sessions_events_and_drops_the_rest() {
        let event = |row_id: u64, session: &str| Event {
            row_id,
            session_id: session.to_owned(),
            at_ms: 100,
            kind: "TOOL".to_owned(),
            name: "Bash".to_owned(),
            turn: None,
        };
        let followed = FollowedSessions::default();
        followed.publish(
            vec!["a".to_owned(), "b".to_owned()],
            vec![event(1, "a"), event(2, "b:sub")],
            Some(2),
            0,
        );
        followed.publish(
            vec!["b".to_owned(), "c".to_owned()],
            vec![event(3, "c")],
            Some(3),
            0,
        );
        let found = followed.json(0).expect("current");
        assert_eq!(found["ids"], json!(["b", "c"]));
        assert_eq!(found["events"][ROW_ID], json!([2, 3]));
    }
}
