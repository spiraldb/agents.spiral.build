//! `GET /activity`: what agents did in a time range, for the Overview, Models and Tools pages.
//!
//! One aggregate adds up the range's rows by time bucket, agent, kind, model, tool and whether the
//! tool failed: how many rows and model requests, their tokens and cost, and how long they took.
//! Only the groups leave ScanDAL, so what a read sends grows with the buckets and the models and
//! tools in use, never with the events. The pages draw their charts and tables from the same groups.

use std::collections::HashMap;

use anyhow::Result;
use arrow_array::RecordBatch;
use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use serde_json::{Value, json};
use spiral::emit::{Aggregate, Emit};
use spiral::expr;
use spiral::{ScanOptions, Table};

use crate::arrow_util::read_all;
use crate::events::TOOL_RESULT;
use crate::platform::LIVE;
use crate::projects::ProjectScope;
use crate::reads::{expression, named, user_table};
use crate::selection::{
    Selection, count, groups_json, is_truncated, llm_call, max, on_kind, sum, usage, when,
};
use crate::server::{ApiError, AppState};

/// The most groups a read keeps apart; more fold into one.
const MAX_GROUPS: u32 = 100_000;
/// Usage columns each group adds up, as a row's own usage.
const USAGE: [&str; 5] = [
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "cost_usd",
];

/// `GET /activity?from_ms=&to_ms=&agent=`: the range's rows added up by bucket, agent, kind,
/// model, tool and failure, with the bucket width the range takes.
pub async fn activity(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let selection = Selection::from_query(&query, None)?;
    let table = user_table(&state, &headers, &scope.id, LIVE).await?;
    Ok(Json(
        read(&table, &selection).await.map_err(ApiError::internal)?,
    ))
}

/// The selection's rows added up, as `/activity` answers.
pub(crate) async fn read(table: &Table, selection: &Selection) -> Result<Value> {
    let bucket_seconds = selection.bucket_seconds();
    let groups = groups(table, selection, bucket_seconds).await?;
    Ok(json!({
        "bucketMs": bucket_seconds * 1_000,
        "isTruncated": is_truncated(&groups)?,
        "groups": groups_json(&groups)?,
    }))
}

async fn groups(table: &Table, selection: &Selection, bucket_seconds: u64) -> Result<RecordBatch> {
    let bucket = expr::call(
        "spql.dt.floor",
        vec![
            expr::col("observed_time"),
            expr::lit(format!("{bucket_seconds}s")),
        ],
    );
    let mut projection = vec![
        named("bucket", bucket)?,
        named("agent", expr::col("agent"))?,
        named("kind", expr::col("kind"))?,
        named("model", expr::col("model"))?,
        // Every agent reports a tool once it returned, so tools count by their results; the replay's
        // call rows would only split each tool's groups by model.
        named("tool_name", on_kind(TOOL_RESULT, "tool_name"))?,
        named("tool_failed", expr::col("tool_failed"))?,
        named("duration_ms", expr::col("duration_ms"))?,
        named("llm_call", when(llm_call(), "kind"))?,
    ];
    for column in USAGE {
        projection.push(named(column, usage(column))?);
    }
    let mut aggregates: Vec<_> = USAGE.iter().map(|column| sum(column, column)).collect();
    aggregates.extend([
        count("llm_calls", "llm_call"),
        sum("duration_ms", "duration_ms"),
        count("timed", "duration_ms"),
        max("max_duration_ms", "duration_ms"),
    ]);
    let scan = table
        .scan(ScanOptions {
            projection: Some(projection),
            filter: Some(expression(selection.filter()?)?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates,
                groups: [
                    "bucket",
                    "agent",
                    "kind",
                    "model",
                    "tool_name",
                    "tool_failed",
                ]
                .map(str::to_owned)
                .to_vec(),
                max_groups: Some(MAX_GROUPS),
            })),
            ..ScanOptions::default()
        })
        .await?;
    read_all(scan).await
}
