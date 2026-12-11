//! `GET /activity`: what agents did in a time range, for the Usage page.
//!
//! One aggregate adds up the range's rows by time bucket, agent, kind, model, tool and whether the
//! tool failed: how many rows and model requests, their tokens, and how long they took. Each group
//! then gets its estimated cost, its tokens at its model's list prices (`prices`), or null for a
//! model without one. Only the groups leave ScanDAL, so what a read sends grows with the buckets
//! and the models and tools in use, never with the events. The page draws its totals and charts
//! from the same groups.
//!
//! People and repositories are not among those groups. Every group is a bucket times every other
//! group column, so a person column would multiply the groups by the people active in each
//! bucket, and a range with many people would pass `MAX_GROUPS` and truncate every total the page
//! shows, not only the breakdown by person. A read that asks for `by=user` or `by=repo` groups by
//! that column and the model in place of model and tool instead, the model so that its groups
//! can be priced. It adds up its buckets in runs, a scan each, short enough to stay under the
//! limit, and reads a run that passes it again in halves; a group's bucket puts it in one run, so
//! the runs' groups together are the range's. It also counts each person's or repository's sessions
//! (conversations), with a second aggregate by that column alone: a group per conversation would
//! pass the limit, as the demo's hundreds of thousands an hour do, so it estimates each group's
//! distinct conversations from a HyperLogLog sketch, within about 2% and nearly exact below a
//! few hundred.
//!
//! Where the activity rollups serve the range (`rollups`), the same aggregates add up their
//! partial rows, a bucket of a group each, in place of the events: the activity rollup for
//! models and tools, the people rollup for a read by person or repository or filtered to one.

use std::collections::HashMap;

use anyhow::{Context, Result};
use arrow_array::cast::AsArray;
use arrow_array::{Array, RecordBatch};
use arrow_select::concat::concat_batches;
use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use futures::future::{BoxFuture, try_join_all};
use serde_json::{Value, json};
use spiral::emit::{Aggregate, Emit};
use spiral::expr::{self, Expr};
use spiral::{Rollup, ScanOptions, Table};

use crate::arrow_util::{column as column_of, i64_values, read_all, strings};
use crate::events::TOOL_RESULT;
use crate::platform::LIVE;
use crate::prices::{CHECKED, with_estimated_cost};
use crate::projects::ProjectScope;
use crate::reads::{SCAN_LANES, expression, named, read_head, table_at};
use crate::rollups::{self, ACTIVITY, PEOPLE_ACTIVITY, SESSIONS};
use crate::selection::{
    BucketRun, Selection, count, distinct, groups_json, is_truncated, llm_call, max, on_kind, sum,
    usage, when,
};
use crate::server::{ApiError, AppState};

/// The most groups a read keeps apart; more fold into one.
const MAX_GROUPS: u32 = 100_000;
/// The most buckets one scan of a read by person or repository adds up. A bucket holds a group per
/// person, agent, kind, failure and model active in it, a few thousand in the demo at any width,
/// so a run of them stays under `MAX_GROUPS`.
const BUCKETS_PER_SCAN: u64 = 30;
/// Usage columns each group adds up, as a row's own usage.
const USAGE: [&str; 4] = [
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
];

/// What a read groups the rows by, besides their bucket, agent, kind and whether a tool failed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Breakdown {
    /// The model and the tool.
    ModelAndTool,
    /// The person the agent reports, `user_id`, and the model.
    User,
    /// The repository the agent reports, `repo`, and the model.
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
            Self::User => vec![
                ("user_id", expr::col("user_id")),
                ("model", expr::col("model")),
            ],
            Self::Repo => vec![("repo", expr::col("repo")), ("model", expr::col("model"))],
        }
    }

    /// The activity rollup that keys this breakdown's groups and `selection`'s filters.
    fn rollup(self, selection: &Selection) -> &'static str {
        let is_by_person = self != Self::ModelAndTool;
        let filters_person = selection.user.is_some() || selection.repo.is_some();
        match is_by_person || filters_person {
            true => PEOPLE_ACTIVITY,
            false => ACTIVITY,
        }
    }

    /// The column whose sessions the read counts: the person's or the repository's.
    fn counted(self) -> Option<&'static str> {
        match self {
            Self::ModelAndTool => None,
            Self::User => Some("user_id"),
            Self::Repo => Some("repo"),
        }
    }

    /// The most buckets one scan of this breakdown's groups adds up, or `None` for a whole range:
    /// only a column of people or repositories multiplies the groups by the values in each bucket.
    fn buckets_per_scan(self) -> Option<u64> {
        match self {
            Self::ModelAndTool => None,
            Self::User | Self::Repo => Some(BUCKETS_PER_SCAN),
        }
    }
}

/// `GET /activity?from_ms=&to_ms=&agent=&user=&repo=&by=`: the range's rows added up by bucket,
/// agent, kind, failure and, as `by` picks, model and tool, person and model (`user`) or
/// repository and model (`repo`), with the bucket width the range takes. A read by person or
/// repository also counts the sessions of each.
pub async fn activity(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let selection = Selection::from_query(&query, None)?;
    let breakdown = Breakdown::from_query(&query)?;
    let head = read_head(&state, &headers, &scope.id).await?;
    let names = [breakdown.rollup(&selection), SESSIONS];
    let allow_rollups = rollups::allowed(&state.auth, &headers, &query).await;
    let source = match rollups::usable(&head, names, &selection, allow_rollups).await {
        Some([activity, sessions]) => Source::Rollups {
            activity: Box::new(activity),
            sessions: Box::new(sessions),
        },
        None => Source::Events(Box::new(table_at(&head, LIVE).await?)),
    };
    Ok(Json(
        read(&source, &selection, breakdown)
            .await
            .map_err(ApiError::internal)?,
    ))
}

/// What a read adds up: the rows of `events`, or the rollups that hold their totals per five
/// minutes.
pub(crate) enum Source {
    Events(Box<Table>),
    /// The activity rollup that keys the read's groups and filters, and the session rollup that
    /// counts sessions.
    Rollups {
        activity: Box<Rollup>,
        sessions: Box<Rollup>,
    },
}

/// The selection's rows added up, as `/activity` answers.
pub(crate) async fn read(
    source: &Source,
    selection: &Selection,
    breakdown: Breakdown,
) -> Result<Value> {
    let bucket_seconds = selection.bucket_seconds();
    let Some(counted) = breakdown.counted() else {
        let groups = groups(source, selection, bucket_seconds, breakdown).await?;
        return Ok(json!({
            "bucketMs": bucket_seconds * 1_000,
            "pricesChecked": CHECKED,
            "isTruncated": is_truncated(&groups)?,
            "groups": groups_json(&with_estimated_cost(&groups)?)?,
        }));
    };
    let (groups, sessions) = tokio::try_join!(
        groups(source, selection, bucket_seconds, breakdown),
        sessions(source, selection, counted)
    )?;
    Ok(json!({
        "bucketMs": bucket_seconds * 1_000,
        "pricesChecked": CHECKED,
        "isTruncated": is_truncated(&groups)? || is_truncated(&sessions)?,
        "groups": groups_json(&with_estimated_cost(&groups)?)?,
        "sessions": session_counts(&sessions, counted)?,
    }))
}

/// Each value of `column` among the selection's rows, with an estimate of its distinct
/// conversations (`sessions`).
async fn sessions(source: &Source, selection: &Selection, column: &str) -> Result<RecordBatch> {
    let (table, filter) = match source {
        Source::Events(table) => (table.as_ref(), selection.filter()?),
        Source::Rollups { sessions, .. } => (sessions.table(), rollups::selected(selection)?),
    };
    let scan = table
        .scan(ScanOptions {
            projection: Some(vec![
                named(column, expr::col(column))?,
                named("root_session_id", expr::col("root_session_id"))?,
            ]),
            filter: Some(expression(filter)?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates: vec![distinct("sessions", "root_session_id")],
                groups: vec![column.to_owned()],
                max_groups: Some(MAX_GROUPS),
                order_by: None,
                limit: None,
            })),
            max_streams: Some(SCAN_LANES),
            ..ScanOptions::default()
        })
        .await?;
    read_all(scan).await
}

/// The values of `column` with conversations among `groups`, and their estimated conversations,
/// as JSON columns: `column` and `sessions`. Rows without a value count under null.
fn session_counts(groups: &RecordBatch, column: &str) -> Result<Value> {
    let values = strings(column_of(groups, column)?.as_ref())?;
    let estimates = i64_values(column_of(groups, "sessions")?.as_ref())?;
    let other = is_other(groups)?;
    let (names, sessions): (Vec<Value>, Vec<Value>) = (0..groups.num_rows())
        .filter_map(|i| {
            let sessions = estimates[i].filter(|sessions| *sessions > 0 && !other[i])?;
            Some((
                json!(values.is_valid(i).then(|| values.value(i))),
                json!(sessions),
            ))
        })
        .unzip();
    Ok(json!({ column: names, "sessions": sessions }))
}

/// Whether each group is the one an aggregate folded the groups past its limit into.
fn is_other(groups: &RecordBatch) -> Result<Vec<bool>> {
    let other = column_of(groups, "scandal.other")?.as_boolean();
    Ok((0..other.len())
        .map(|i| other.is_valid(i) && other.value(i))
        .collect())
}

/// The selection's groups, from one scan per run of its buckets; the runs share the lanes of one
/// scan.
async fn groups(
    source: &Source,
    selection: &Selection,
    bucket_seconds: u64,
    breakdown: Breakdown,
) -> Result<RecordBatch> {
    let runs = selection.bucket_runs(bucket_seconds, breakdown.buckets_per_scan());
    let lanes = SCAN_LANES.div_ceil(runs.len().max(1));
    let scans = runs
        .into_iter()
        .map(|run| run_groups(source, selection, run, lanes, bucket_seconds, breakdown));
    let runs = try_join_all(scans).await?;
    let schema = runs.first().context("a range has a bucket")?.schema();
    Ok(concat_batches(&schema, &runs)?)
}

/// The groups of `run`'s buckets. A run whose scan still passes `MAX_GROUPS` is read again as two
/// halves sharing its lanes, down to a single bucket, whose groups then fold as any read's do.
fn run_groups<'a>(
    source: &'a Source,
    selection: &'a Selection,
    run: BucketRun,
    lanes: usize,
    bucket_seconds: u64,
    breakdown: Breakdown,
) -> BoxFuture<'a, Result<RecordBatch>> {
    Box::pin(async move {
        let groups = match source {
            Source::Events(table) => {
                event_groups(table, selection, run, lanes, bucket_seconds, breakdown).await?
            }
            Source::Rollups { activity, .. } => {
                rolled_up_groups(activity, selection, run, lanes, bucket_seconds, breakdown).await?
            }
        };
        if !is_truncated(&groups)? {
            return Ok(groups);
        }
        let Some((early, late)) = run.halves(bucket_seconds) else {
            return Ok(groups);
        };
        let lanes = lanes.div_ceil(2);
        let (early, late) = tokio::try_join!(
            run_groups(source, selection, early, lanes, bucket_seconds, breakdown),
            run_groups(source, selection, late, lanes, bucket_seconds, breakdown),
        )?;
        Ok(concat_batches(&groups.schema(), [&early, &late])?)
    })
}

/// The groups from the rollup's partial rows: their buckets widened to `bucket_seconds`, their
/// counts and sums added up and the greatest of their longest durations.
async fn rolled_up_groups(
    rollup: &Rollup,
    selection: &Selection,
    run: BucketRun,
    lanes: usize,
    bucket_seconds: u64,
    breakdown: Breakdown,
) -> Result<RecordBatch> {
    let mut projection = vec![named("bucket", rollups::bucket_of(bucket_seconds))?];
    let mut group_columns = vec!["bucket".to_owned()];
    let keys = ["agent", "kind", "tool_failed"]
        .into_iter()
        .chain(breakdown.columns().into_iter().map(|(column, _)| column));
    for key in keys {
        projection.push(named(key, expr::col(key))?);
        group_columns.push(key.to_owned());
    }
    let mut aggregates = Vec::new();
    for state in ["rows", "llm_calls", "duration_ms", "timed"]
        .into_iter()
        .chain(USAGE)
    {
        projection.push(named(state, expr::col(state))?);
        aggregates.push(sum(state, state));
    }
    projection.push(named("max_duration_ms", expr::col("max_duration_ms"))?);
    aggregates.push(max("max_duration_ms", "max_duration_ms"));
    let scan = rollup
        .table()
        .scan(ScanOptions {
            projection: Some(projection),
            filter: Some(expression(
                run.narrow(rollups::selected(selection)?, "bucket")?,
            )?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates,
                groups: group_columns,
                max_groups: Some(MAX_GROUPS),
                order_by: None,
                limit: None,
            })),
            max_streams: Some(lanes),
            ..ScanOptions::default()
        })
        .await?;
    rollups::without_partial_rows(&read_all(scan).await?)
}

async fn event_groups(
    table: &Table,
    selection: &Selection,
    run: BucketRun,
    lanes: usize,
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
            filter: Some(expression(
                run.narrow(selection.filter()?, "observed_time")?,
            )?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates,
                groups: group_columns,
                max_groups: Some(MAX_GROUPS),
                order_by: None,
                limit: None,
            })),
            max_streams: Some(lanes),
            ..ScanOptions::default()
        })
        .await?;
    read_all(scan).await
}

#[cfg(test)]
mod tests {
    use reqwest_middleware::reqwest::Url;
    use spiral::scandal::ScandalConfig;
    use spiral::{Client, TableRoot, TableWrite};

    use super::*;
    use crate::otlp;

    /// A Claude Code prompt record per `(session, person)`, received at one second.
    fn prompts(records: &[(&str, &str)]) -> RecordBatch {
        let records: Vec<Value> = records
            .iter()
            .map(|(session, person)| {
                json!({"attributes": [
                    {"key": "event.name", "value": {"stringValue": "user_prompt"}},
                    {"key": "session.id", "value": {"stringValue": session}},
                    {"key": "user.id", "value": {"stringValue": person}},
                ]})
            })
            .collect();
        let request = serde_json::from_value(json!({"resourceLogs": [{
            "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "claude-code"}}]},
            "scopeLogs": [{"logRecords": records}],
        }]}))
        .unwrap();
        otlp::rows(&request, 1_000_000_000).unwrap()
    }

    #[tokio::test]
    async fn a_read_by_person_counts_each_ones_conversations_once() {
        let directory =
            std::env::temp_dir().join(format!("agents-activity-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let root = TableRoot::directory(&Url::from_directory_path(&directory).unwrap()).unwrap();
        let client = Client::builder()
            .api_url("http://control-plane.invalid/")
            .embedded_scandal(ScandalConfig {
                local_files: true,
                ..ScandalConfig::default()
            })
            .build()
            .unwrap();
        let mut write = TableWrite::create_at(&client, &root, crate::events::schema()).unwrap();
        write
            .append(prompts(&[("s1", "ana"), ("s1", "ana"), ("s2", "ana")]))
            .await
            .unwrap();
        write
            .append(prompts(&[("s2", "ana"), ("s3", "ana"), ("s4", "bo")]))
            .await
            .unwrap();
        let table = write.finish().await.unwrap();
        let selection = Selection {
            from_ms: 0,
            to_ms: 60_000,
            ..Selection::default()
        };
        let read = read(
            &Source::Events(Box::new(table)),
            &selection,
            Breakdown::User,
        )
        .await
        .unwrap();
        let people = read["sessions"]["user_id"].as_array().unwrap();
        let sessions = read["sessions"]["sessions"].as_array().unwrap();
        let mut counts: Vec<(&str, u64)> = people
            .iter()
            .zip(sessions)
            .map(|(person, sessions)| (person.as_str().unwrap(), sessions.as_u64().unwrap()))
            .collect();
        counts.sort();
        assert_eq!(counts, [("ana", 3), ("bo", 1)]);
        assert_eq!(read["isTruncated"], false);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
