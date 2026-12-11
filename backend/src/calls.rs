//! `GET /calls`: the newest rows behind one of the Usage page's figures, for its side panel.
//!
//! An LLM call is a row that reports a model request's usage: an `api_request` row, or the first
//! row of the message the model returned. A tool call is a `tool_result` row: every agent reports
//! a tool once it returned, with whether it failed. An agent run starts with a `prompt` row. An
//! error is a failed tool call or a failed model request (`api_error`). Only the newest rows leave
//! ScanDAL, and no text: a row links to its conversation, whose page reads the rest.

use std::collections::HashMap;

use anyhow::Result;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use serde_json::{Value, json};
use spiral::emit::{Emit, SortKey, TopK};
use spiral::expr::{self, Expr};
use spiral::{ScanOptions, Table};

use crate::arrow_util::read_all;
use crate::events::{API_ERROR, PROMPT, TOOL_RESULT};
use crate::exposure;
use crate::platform::LIVE;
use crate::projects::ProjectScope;
use crate::reads::{SCAN_LANES, expression, json_columns, read_table};
use crate::selection::{Selection, llm_call};
use crate::server::{ApiError, AppState};

/// Calls a read returns, newest first.
const NEWEST: u32 = 200;
const COLUMNS: [&str; 16] = [
    "observed_time",
    "event_time",
    "duration_ms",
    "agent",
    "session_id",
    "root_session_id",
    "kind",
    "event_name",
    "model",
    "tool_name",
    "tool_failed",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
];

/// `GET /calls?type=llm|tool|prompt|error|api_error&from_ms=&to_ms=&agent=&model=&tool=&user=&repo=&failed=`:
/// the range's newest rows of a type, of one model, tool, person or repository (which the
/// selection filters), or only failed tool calls, when the query says so. The Exposure page's
/// rows add `file`, `program`, `flag`, `mcp_server` and `mcp_tool` (see `exposure::calls_filter`).
pub async fn calls(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let selection = Selection::from_query(&query, None)?;
    let of_type = match query.get("type").map(String::as_str) {
        Some("llm") => llm_call(),
        Some("tool") => is_kind(TOOL_RESULT),
        Some("prompt") => is_kind(PROMPT),
        Some("error") => expr::or(
            expr::and(
                is_kind(TOOL_RESULT),
                expr::eq(expr::col("tool_failed"), expr::lit(true)),
            ),
            is_kind(API_ERROR),
        ),
        Some("api_error") => is_kind(API_ERROR),
        _ => {
            return Err(ApiError::new(
                422,
                "type must be llm, tool, prompt, error or api_error",
            ));
        }
    };
    let equal = |column: &str, name: &str| {
        query
            .get(name)
            .filter(|value| !value.is_empty())
            .map(|value| expr::eq(expr::col(column), expr::lit(value.as_str())))
    };
    let only_failed = query
        .get("failed")
        .is_some_and(|value| value == "true")
        .then(|| expr::eq(expr::col("tool_failed"), expr::lit(true)));
    let filter = [
        Some(selection.filter().map_err(ApiError::internal)?),
        Some(of_type),
        equal("model", "model"),
        equal("tool_name", "tool"),
        only_failed,
        exposure::calls_filter(&query),
    ];
    let filter = expr::and_collect(filter.into_iter().flatten()).expect("a time range");
    let table = read_table(&state, &headers, &scope.id, LIVE).await?;
    Ok(Json(
        newest(&table, filter).await.map_err(ApiError::internal)?,
    ))
}

fn is_kind(kind: &str) -> Expr {
    expr::eq(expr::col("kind"), expr::lit(kind))
}

/// The newest rows `filter` keeps, as `/calls` answers.
async fn newest(table: &Table, filter: Expr) -> Result<Value> {
    let scan = table
        .scan(ScanOptions {
            columns: Some(COLUMNS.map(str::to_owned).to_vec()),
            filter: Some(expression(filter)?),
            emit: Some(Emit::TopK(TopK {
                k: NEWEST,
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
    Ok(json!({ "calls": json_columns(&read_all(scan).await?)? }))
}
