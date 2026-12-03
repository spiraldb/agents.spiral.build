//! `/api/live`: what the Live page shows, read from the rollups after each fold.
//!
//! A page's first read takes the activity of its window and the sessions active in the last few
//! minutes; each later read takes what the rollups gained after the batches it has, one cursor per
//! rollup table, as each table folds on its own. What a read sends grows with the seconds and the
//! sessions on screen, never with the events. The lanes' sessions and events come from
//! `/api/live/followed` (see `followed`).

use std::collections::HashMap;

use anyhow::Result;
use arrow_array::{Array, RecordBatch};
use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use serde_json::{Value, json};
use spiral::emit::{Aggregate, AggregateFunction, ColumnAggregate, Emit, NamedAggregate};
use spiral::expr::{self, Expr};
use spiral::{ScanOptions, Table};

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::platform::{ACTIVITY, SESSIONS};
use crate::projects::ProjectScope;
use crate::reads::{expression, timestamp_literal, user_table};
use crate::server::{ApiError, AppState, query_int};
use crate::sessions::{active_since, sessions};
use crate::snapshot::admit;

/// How far back a first read takes sessions: those that worked in the last five minutes are the
/// ones the page's counts, lanes and feed show.
pub const RECENT_MS: i64 = 5 * 60_000;
/// The most cells an activity read keeps apart: an hour of seconds of each kind, with room.
const MAX_CELLS: u32 = 50_000;

/// Events and tokens of one second and kind: `(second in ms, kind, events, tokens)`.
pub type Cell = (i64, String, i64, i64);

pub fn after_batch(after: i64) -> Expr {
    expr::gt(expr::col("batch_seq"), expr::lit(after))
}

/// `activity_by_second` rows whose second is at or after `since_ms`.
pub fn second_since(since_ms: i64) -> Result<Expr> {
    Ok(expr::gt_eq(
        expr::col("second"),
        timestamp_literal(since_ms.saturating_mul(1_000_000))?,
    ))
}

/// `rows` of `activity_by_second`, or as an aggregate adds them up by second and kind, as cells and
/// the batch each came from (for an aggregate, the newest).
pub fn cells(rows: &RecordBatch) -> Result<Vec<(i64, Cell)>> {
    let batches = i64_values(column(rows, "batch_seq")?.as_ref())?;
    let seconds = i64_values(column(rows, "second")?.as_ref())?;
    let kinds = strings(column(rows, "kind")?.as_ref())?;
    let events = i64_values(column(rows, "events")?.as_ref())?;
    let tokens = i64_values(column(rows, "tokens")?.as_ref())?;
    Ok((0..rows.num_rows())
        .filter_map(|i| {
            let second = seconds[i]?;
            (!kinds.is_null(i)).then(|| {
                (
                    batches[i].unwrap_or(-1),
                    (
                        second / 1_000_000,
                        kinds.value(i).to_owned(),
                        events[i].unwrap_or(0),
                        tokens[i].unwrap_or(0),
                    ),
                )
            })
        })
        .collect())
}

/// A cell as `/api/live` sends it.
pub fn cell_json((second, kind, events, tokens): &Cell) -> Value {
    json!([second, kind, events, tokens])
}

/// `activity_by_second` rows after batch `after` whose second is at or after `since_ms`, added up
/// by second and kind.
pub async fn activity_rows(table: &Table, after: i64, since_ms: i64) -> Result<RecordBatch> {
    let sum = |name: &str, function: fn(ColumnAggregate) -> AggregateFunction| NamedAggregate {
        name: name.to_owned(),
        function: function(ColumnAggregate {
            column: name.to_owned(),
        }),
    };
    let scan = table
        .scan(ScanOptions {
            filter: Some(expression(expr::and(
                after_batch(after),
                second_since(since_ms)?,
            ))?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates: vec![
                    sum("events", AggregateFunction::Sum),
                    sum("tokens", AggregateFunction::Sum),
                    sum("batch_seq", AggregateFunction::Max),
                ],
                groups: vec!["second".to_owned(), "kind".to_owned()],
                max_groups: Some(MAX_CELLS),
            })),
            ..ScanOptions::default()
        })
        .await?;
    read_all(scan).await
}

/// `GET /api/live?since_ms=&after_activity=&after_sessions=`: the activity per second and kind
/// since `since_ms`, and the sessions, added up over the rollup batches after each cursor. A
/// cursor below zero asks for a first read: the window's activity and the sessions active in the
/// last few minutes. The page adds what it gets to what it has.
///
/// For the demo, the snapshot answers whatever it holds; the rest reads the rollups.
pub async fn poll(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let since_ms = query_int(&query, "since_ms", 0)?;
    let after_activity = query_int(&query, "after_activity", -1)?;
    let after_sessions = query_int(&query, "after_sessions", -1)?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    if scope.is_demo
        && let Some(found) = state
            .snapshot
            .live(since_ms, after_activity, after_sessions, now_ms)
    {
        admit(&state, &headers, &[ACTIVITY, SESSIONS]).await?;
        return Ok(Json(found));
    }
    let (activity_table, session_table) = tokio::try_join!(
        user_table(&state, &headers, &scope.id, ACTIVITY),
        user_table(&state, &headers, &scope.id, SESSIONS),
    )?;
    let recent = if after_sessions < 0 {
        active_since(now_ms - RECENT_MS)
    } else {
        active_since(since_ms)
    }
    .map_err(ApiError::internal)?;
    let (activity, found) = tokio::try_join!(
        activity_rows(&activity_table, after_activity, since_ms),
        sessions(
            &session_table,
            expr::and(after_batch(after_sessions), recent)
        ),
    )
    .map_err(ApiError::internal)?;
    let activity = cells(&activity).map_err(ApiError::internal)?;
    let newest_activity = activity.iter().map(|(batch, _)| *batch).max();
    let newest_sessions = found.iter().map(|s| s.batch).max();
    Ok(Json(json!({
        "afterActivity": newest_activity.unwrap_or(after_activity).max(after_activity),
        "afterSessions": newest_sessions.unwrap_or(after_sessions).max(after_sessions),
        "activity": activity.iter().map(|(_, cell)| cell_json(cell)).collect::<Vec<_>>(),
        "sessions": found.iter().map(|s| s.json()).collect::<Vec<_>>(),
        "measuredAt": chrono::Utc::now().timestamp_millis(),
    })))
}
