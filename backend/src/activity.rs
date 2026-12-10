//! `GET /activity`: what agents did in a time range, for the Usage page.
//!
//! One aggregate adds up the range's rows by time bucket, agent, kind, model, tool and whether the
//! tool failed: how many rows and model requests, their tokens and cost, and how long they took.
//! Only the groups leave ScanDAL, so what a read sends grows with the buckets and the models and
//! tools in use, never with the events. The page draws its totals and charts from the same groups.
//!
//! People and repositories are not among those groups. Every group is a bucket times every other
//! group column, so a person column would multiply the groups by the people active in each
//! bucket, and a range with many people would pass `MAX_GROUPS` and truncate every total the page
//! shows, not only the breakdown by person. A read that asks for `by=user` or `by=repo` groups by
//! that column in place of model and tool instead. Only that read can pass the limit on many
//! people or repositories, and when it does, it reports `isTruncated` like any other.

use std::collections::HashMap;

use anyhow::Result;
use arrow_array::RecordBatch;
use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use serde_json::{Value, json};
use spiral::emit::{Aggregate, Emit};
use spiral::expr::{self, Expr};
use spiral::{ScanOptions, Table};

use crate::arrow_util::read_all;
use crate::events::TOOL_RESULT;
use crate::platform::LIVE;
use crate::projects::ProjectScope;
use crate::reads::{expression, named, read_table};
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

/// What a read groups the rows by, besides their bucket, agent, kind and whether a tool failed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Breakdown {
    /// The model and the tool.
    ModelAndTool,
    /// The person the agent reports, `user_id`.
    User,
    /// The repository the agent reports, `repo`.
    Repo,
}

impl Breakdown {
    /// The breakdown a query's `by` names: `user`, `repo`, or none for models and tools.
    fn from_query(query: &HashMap<String, String>) -> Result<Self, ApiError> {
        match query.get("by").map(String::as_str) {
            None | Some("") => Ok(Self::ModelAndTool),
            Some("user") => Ok(Self::User),
            Some("repo") => Ok(Self::Repo),
            Some(_) => Err(ApiError::new(422, "by must be user or repo")),
        }
    }

    /// The group columns this breakdown adds, each with the expression it groups.
    fn columns(self) -> Vec<(&'static str, Expr)> {
        match self {
            // Every agent reports a tool once it returned, so tools count by their results.
            Self::ModelAndTool => vec![
                ("model", expr::col("model")),
                ("tool_name", on_kind(TOOL_RESULT, "tool_name")),
            ],
            Self::User => vec![("user_id", expr::col("user_id"))],
            Self::Repo => vec![("repo", expr::col("repo"))],
        }
    }
}

/// `GET /activity?from_ms=&to_ms=&agent=&by=`: the range's rows added up by bucket, agent, kind,
/// failure and, as `by` picks, model and tool, person (`user`) or repository (`repo`), with the
/// bucket width the range takes.
pub async fn activity(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let selection = Selection::from_query(&query, None)?;
    let breakdown = Breakdown::from_query(&query)?;
    let table = read_table(&state, &headers, &scope.id, LIVE).await?;
    Ok(Json(
        read(&table, &selection, breakdown)
            .await
            .map_err(ApiError::internal)?,
    ))
}

/// The selection's rows added up, as `/activity` answers.
pub(crate) async fn read(
    table: &Table,
    selection: &Selection,
    breakdown: Breakdown,
) -> Result<Value> {
    let bucket_seconds = selection.bucket_seconds();
    let groups = groups(table, selection, bucket_seconds, breakdown).await?;
    Ok(json!({
        "bucketMs": bucket_seconds * 1_000,
        "isTruncated": is_truncated(&groups)?,
        "groups": groups_json(&groups)?,
    }))
}

async fn groups(
    table: &Table,
    selection: &Selection,
    bucket_seconds: u64,
    breakdown: Breakdown,
) -> Result<RecordBatch> {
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
        named("tool_failed", expr::col("tool_failed"))?,
        named("duration_ms", expr::col("duration_ms"))?,
        named("llm_call", when(llm_call(), "kind"))?,
    ];
    let mut group_columns = ["bucket", "agent", "kind", "tool_failed"]
        .map(str::to_owned)
        .to_vec();
    for (column, grouped) in breakdown.columns() {
        projection.push(named(column, grouped)?);
        group_columns.push(column.to_owned());
    }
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
                groups: group_columns,
                max_groups: Some(MAX_GROUPS),
            })),
            ..ScanOptions::default()
        })
        .await?;
    read_all(scan).await
}
