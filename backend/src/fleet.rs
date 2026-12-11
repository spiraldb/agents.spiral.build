//! `GET /fleet`: what the most recently active conversations in a time range were doing, for the
//! fleet timeline above the session list.
//!
//! One read picks the conversations whose rows arrived last, as the list's latest page does; a
//! second reads only the rows that mark what their sessions were doing (prompts, responses, model
//! requests and tool results) in the columns that place them on a time axis, and a third their
//! titles. No text leaves ScanDAL but the titles. Where the session rollups serve the range, they
//! pick the conversations and title them, and say when their first rows in it arrived, so the
//! read of their rows starts there rather than at the range's start.

use std::collections::HashMap;

use anyhow::Result;
use arrow_array::RecordBatch;
use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use serde_json::{Value, json};
use spiral::emit::{Emit, SortKey, TopK};
use spiral::expr::{self, Expr};
use spiral::{ScanOptions, Table};

use crate::arrow_util::read_all;
use crate::conversations::{Source, Title, first_arrival_ms, latest, titles};
use crate::events::{API_REQUEST, PROMPT, RESPONSE, TOOL_RESULT};
use crate::platform::LIVE;
use crate::projects::ProjectScope;
use crate::reads::{SCAN_LANES, expression, json_columns, read_head, table_at};
use crate::rollups;
use crate::selection::{Selection, any_of};
use crate::server::{ApiError, AppState};

/// Conversations the timeline draws, most recently active first. A replayed conversation has at
/// most 800 rows, about two thirds of them of the kinds read here, so 15 fit within `MOST_ROWS`.
const CONVERSATIONS: usize = 15;
/// The most rows a read returns, newest first: the most a ScanDAL top-k keeps. At roughly 130
/// bytes a row as JSON columns, the answer stays near 1.3 MB. A range that holds more loses its
/// oldest rows first and says so.
const MOST_ROWS: u32 = 10_000;
/// The kinds that mark what a session was doing: a prompt and the response before it bound a wait
/// on the developer, model requests and tool results carry how long they took.
const KINDS: [&str; 4] = [PROMPT, RESPONSE, API_REQUEST, TOOL_RESULT];
const COLUMNS: [&str; 10] = [
    "observed_time",
    "event_time",
    "duration_ms",
    "agent",
    "agent_type",
    "session_id",
    "parent_session_id",
    "root_session_id",
    "kind",
    "tool_failed",
];

/// `GET /fleet?from_ms=&to_ms=&agent=&user=&repo=`: the rows of the range's most recently active
/// conversations that place their sessions' model requests, tool calls and waits on a time axis,
/// with each conversation's title.
pub async fn fleet(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let selection = Selection::from_query(&query, None)?;
    let head = read_head(&state, &headers, &scope.id).await?;
    let allow_rollups = rollups::allowed(&state.auth, &headers, &query).await;
    let (events, rolled_up) = tokio::join!(
        table_at(&head, LIVE),
        Source::rollups(&head, &selection, allow_rollups)
    );
    let events = events?;
    let source = rolled_up.unwrap_or_else(|| Source::Events(Box::new(events.clone())));
    Ok(Json(
        read(&events, &source, &selection)
            .await
            .map_err(ApiError::internal)?,
    ))
}

/// The selection's most recently active conversations, as `/fleet` answers.
async fn read(events: &Table, source: &Source, selection: &Selection) -> Result<Value> {
    let pick = latest(source, selection, 0).await?;
    let ids: Vec<String> = pick.ids.iter().take(CONVERSATIONS).cloned().collect();
    let (rows, titles) = match any_of("root_session_id", &ids) {
        None => (None, HashMap::new()),
        Some(in_fleet) => {
            let rows = async {
                let from_ms = first_arrival_ms(source, selection, &ids).await?;
                let selection = Selection {
                    from_ms: from_ms.map_or(selection.from_ms, |ms| ms.max(selection.from_ms)),
                    ..selection.clone()
                };
                activity(events, &selection, in_fleet).await
            };
            let (rows, titles) = tokio::try_join!(rows, titles(source, selection, &ids))?;
            (Some(rows), titles)
        }
    };
    let is_truncated = rows
        .as_ref()
        .is_some_and(|rows| rows.num_rows() >= MOST_ROWS as usize);
    let rows = match &rows {
        Some(rows) => json_columns(rows)?,
        None => json!({}),
    };
    Ok(json!({
        "total": pick.total,
        "hasMore": pick.has_more || pick.ids.len() > ids.len(),
        "isTruncated": is_truncated,
        "rows": rows,
        "titles": title_columns(&ids, &titles),
    }))
}

/// The newest rows of the conversations `in_fleet` keeps that mark what their sessions did.
async fn activity(table: &Table, selection: &Selection, in_fleet: Expr) -> Result<RecordBatch> {
    let kinds = KINDS.map(str::to_owned);
    let of_kind = any_of("kind", &kinds).expect("kinds are named");
    let scan = table
        .scan(ScanOptions {
            columns: Some(COLUMNS.map(str::to_owned).to_vec()),
            filter: Some(expression(expr::and(
                expr::and(selection.filter()?, in_fleet),
                of_kind,
            ))?),
            emit: Some(Emit::TopK(TopK {
                k: MOST_ROWS,
                keys: vec![SortKey {
                    column: "observed_time".to_owned(),
                    descending: Some(true),
                    nulls_first: None,
                }],
            })),
            max_streams: Some(SCAN_LANES),
            ..ScanOptions::default()
        })
        .await?;
    read_all(scan).await
}

/// Each conversation's title and first prompt, as columns in the order of `ids`.
fn title_columns(ids: &[String], titles: &HashMap<String, Title>) -> Value {
    let (title, first_prompt): (Vec<Value>, Vec<Value>) = ids
        .iter()
        .map(|id| {
            let found = titles.get(id);
            (
                json!(found.and_then(|t| t.title.as_deref())),
                json!(found.and_then(|t| t.first_prompt.as_deref())),
            )
        })
        .unzip();
    json!({ "root_session_id": ids, "title": title, "first_prompt": first_prompt })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_follow_the_conversations_order_with_nulls_for_untitled_ones() {
        let ids = ["b", "a"].map(str::to_owned).to_vec();
        let titles = HashMap::from([(
            "a".to_owned(),
            Title {
                first_prompt: Some("Fix the build".to_owned()),
                ..Title::default()
            },
        )]);
        assert_eq!(
            title_columns(&ids, &titles),
            json!({
                "root_session_id": ["b", "a"],
                "title": [null, null],
                "first_prompt": [null, "Fix the build"],
            })
        );
    }
}
