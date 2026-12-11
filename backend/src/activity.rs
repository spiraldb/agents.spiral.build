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
//! can be priced, and counts the kinds of row the page draws by person (agent runs, tool calls,
//! tool failures and errors) in each group instead of keeping every kind and failure apart. Once
//! priced, the groups of one bucket, agent and person or repository add up across models, so what
//! it sends grows with the people active in each bucket, not with their models and kinds of row.
//! It adds up its buckets in runs, a scan each, short enough to stay under the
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
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::cast::AsArray;
use arrow_array::{
    Array, ArrayRef, Float64Array, Int64Array, RecordBatch, StringArray, UInt32Array,
};
use arrow_schema::{DataType, Field, Schema};
use arrow_select::concat::concat_batches;
use arrow_select::take::take;
use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use futures::future::{BoxFuture, try_join_all};
use serde_json::{Value, json};
use spiral::emit::{Aggregate, Emit, ROWS_COLUMN};
use spiral::expr::{self, Expr};
use spiral::{Rollup, ScanOptions, Table};

use crate::arrow_util::{column as column_of, i64_values, read_all, strings};
use crate::events::{API_ERROR, PROMPT, TOOL_RESULT};
use crate::platform::LIVE;
use crate::prices::{CHECKED, ESTIMATED_COST, estimate, tokens_of, with_estimated_cost};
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
/// person, agent and model active in it, several hundred in the demo at any width, so a run of
/// them stays under `MAX_GROUPS`.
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

    /// Whether each kind of row and tool failure is a group of its own, which the page's own read
    /// needs for its charts by kind; a read by person or repository counts them in each group
    /// instead (`counted_kinds`).
    fn keeps_kinds_apart(self) -> bool {
        self == Self::ModelAndTool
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

/// The kinds of row a read by person or repository counts in each group, each by the condition a
/// row meets: the ones the page draws by person.
fn counted_kinds() -> [(&'static str, Expr); 4] {
    let kind_is = |kind: &str| expr::eq(expr::col("kind"), expr::lit(kind));
    let tool_failed = expr::and(kind_is(TOOL_RESULT), expr::col("tool_failed"));
    [
        ("agent_runs", kind_is(PROMPT)),
        ("tool_calls", kind_is(TOOL_RESULT)),
        ("tool_failures", tool_failed.clone()),
        ("errors", expr::or(tool_failed, kind_is(API_ERROR))),
    ]
}

/// `GET /activity?from_ms=&to_ms=&agent=&user=&repo=&by=`: the range's rows added up by bucket
/// and agent, with the bucket width the range takes: by kind, failure, model and tool, or, as `by`
/// picks, by person (`user`) or repository (`repo`) with each one's kinds of row counted, its
/// models' tokens priced and added up, and its sessions counted.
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
        "groups": groups_json(&priced_across_models(&groups, counted)?)?,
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

/// The groups of a read by `column`, each priced by its model and then added up across models: a
/// group per bucket, agent and value of `column`, with its estimated cost and the tokens of models
/// without a list price (`unpriced_tokens`), which no estimate includes. The group of the groups
/// past the limit stays apart from the rest.
fn priced_across_models(groups: &RecordBatch, column: &str) -> Result<RecordBatch> {
    let keys = ["bucket", "agent", column, "scandal.other"];
    let buckets = i64_values(column_of(groups, "bucket")?.as_ref())?;
    let agents = strings(column_of(groups, "agent")?.as_ref())?;
    let values = strings(column_of(groups, column)?.as_ref())?;
    let other = is_other(groups)?;
    let mut summed = vec![("rows", row_counts(groups)?)];
    let counted = counted_kinds().map(|(name, _)| name);
    for name in ["llm_calls"].into_iter().chain(USAGE).chain(counted) {
        summed.push((name, i64_values(column_of(groups, name)?.as_ref())?));
    }
    let (models, tokens) = tokens_of(groups)?;

    let mut slots = HashMap::new();
    let mut firsts: Vec<u32> = Vec::new();
    let mut sums = vec![Vec::<i64>::new(); summed.len()];
    let (mut costs, mut unpriced) = (Vec::<f64>::new(), Vec::<i64>::new());
    for i in 0..groups.num_rows() {
        let key = (buckets[i], text(&agents, i), text(&values, i), other[i]);
        let slot = *slots.entry(key).or_insert_with(|| {
            firsts.push(u32::try_from(i).expect("a batch's rows fit in u32"));
            sums.iter_mut().for_each(|sum| sum.push(0));
            costs.push(0.0);
            unpriced.push(0);
            firsts.len() - 1
        });
        for (sum, (_, values)) in sums.iter_mut().zip(&summed) {
            sum[slot] += values[i].unwrap_or(0);
        }
        match estimate(models[i].as_deref(), tokens[i]) {
            Some(usd) => costs[slot] += usd,
            None => unpriced[slot] += tokens[i].total(),
        }
    }

    let firsts = UInt32Array::from(firsts);
    let schema = groups.schema();
    let mut fields = Vec::new();
    let mut columns: Vec<ArrayRef> = Vec::new();
    for key in keys {
        fields.push(schema.field_with_name(key)?.clone());
        columns.push(take(column_of(groups, key)?.as_ref(), &firsts, None)?);
    }
    for ((name, _), sum) in summed.iter().zip(sums) {
        fields.push(Field::new(*name, DataType::Int64, false));
        columns.push(Arc::new(Int64Array::from(sum)));
    }
    fields.push(Field::new(ESTIMATED_COST, DataType::Float64, false));
    columns.push(Arc::new(Float64Array::from(costs)));
    fields.push(Field::new("unpriced_tokens", DataType::Int64, false));
    columns.push(Arc::new(Int64Array::from(unpriced)));
    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns,
    )?)
}

/// The text at `i`, or none for null.
fn text(array: &StringArray, i: usize) -> Option<&str> {
    array.is_valid(i).then(|| array.value(i))
}

/// Each group's rows: ScanDAL's count of the events it read, or what a rollup's partial rows'
/// counts add up to.
fn row_counts(groups: &RecordBatch) -> Result<Vec<Option<i64>>> {
    let counts = groups
        .column_by_name("rows")
        .or_else(|| groups.column_by_name(ROWS_COLUMN))
        .context("no row count")?;
    i64_values(counts.as_ref())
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

/// The groups from the rollup's partial rows: their buckets widened to `bucket_seconds` and their
/// counts and sums added up. A read that keeps kinds apart also takes the greatest of their
/// longest durations; one by person or repository adds up the rows of each kind it counts.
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
    let keys = ["agent"]
        .into_iter()
        .chain(breakdown.columns().into_iter().map(|(column, _)| column));
    for key in keys {
        projection.push(named(key, expr::col(key))?);
        group_columns.push(key.to_owned());
    }
    let mut aggregates = Vec::new();
    for state in ["rows", "llm_calls"].into_iter().chain(USAGE) {
        projection.push(named(state, expr::col(state))?);
        aggregates.push(sum(state, state));
    }
    if breakdown.keeps_kinds_apart() {
        for key in ["kind", "tool_failed"] {
            projection.push(named(key, expr::col(key))?);
            group_columns.push(key.to_owned());
        }
        for state in ["duration_ms", "timed"] {
            projection.push(named(state, expr::col(state))?);
            aggregates.push(sum(state, state));
        }
        projection.push(named("max_duration_ms", expr::col("max_duration_ms"))?);
        aggregates.push(max("max_duration_ms", "max_duration_ms"));
    } else {
        for (name, condition) in counted_kinds() {
            projection.push(named(name, when(condition, "rows"))?);
            aggregates.push(sum(name, name));
        }
    }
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
        named("llm_call", when(llm_call(), "kind"))?,
    ];
    let mut group_columns = vec!["bucket".to_owned(), "agent".to_owned()];
    for (column, grouped) in breakdown.columns() {
        projection.push(named(column, grouped)?);
        group_columns.push(column.to_owned());
    }
    for column in USAGE {
        projection.push(named(column, usage(column))?);
    }
    let mut aggregates: Vec<_> = USAGE.iter().map(|column| sum(column, column)).collect();
    aggregates.push(count("llm_calls", "llm_call"));
    if breakdown.keeps_kinds_apart() {
        for key in ["kind", "tool_failed"] {
            projection.push(named(key, expr::col(key))?);
            group_columns.push(key.to_owned());
        }
        projection.push(named("duration_ms", expr::col("duration_ms"))?);
        aggregates.extend([
            sum("duration_ms", "duration_ms"),
            count("timed", "duration_ms"),
            max("max_duration_ms", "duration_ms"),
        ]);
    } else {
        for (name, condition) in counted_kinds() {
            projection.push(named(name, when(condition, "kind"))?);
            aggregates.push(count(name, name));
        }
    }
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

    use crate::prices::Tokens;

    /// A Claude Code record of `event` in `session` by `person`, with `attributes` besides.
    fn record(event: &str, session: &str, person: &str, attributes: &[(&str, Value)]) -> Value {
        let mut all = vec![
            json!({"key": "event.name", "value": {"stringValue": event}}),
            json!({"key": "session.id", "value": {"stringValue": session}}),
            json!({"key": "user.id", "value": {"stringValue": person}}),
        ];
        all.extend(
            attributes
                .iter()
                .map(|(key, value)| json!({"key": key, "value": value})),
        );
        json!({ "attributes": all })
    }

    /// `records` as `events` rows, received at one second.
    fn rows(records: Vec<Value>) -> RecordBatch {
        let request = serde_json::from_value(json!({"resourceLogs": [{
            "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "claude-code"}}]},
            "scopeLogs": [{"logRecords": records}],
        }]}))
        .unwrap();
        otlp::rows(&request, 1_000_000_000).unwrap()
    }

    /// A prompt record per `(session, person)`.
    fn prompts(records: &[(&str, &str)]) -> Vec<Value> {
        records
            .iter()
            .map(|(session, person)| record("user_prompt", session, person, &[]))
            .collect()
    }

    /// A model request of `model` that used `input` and `output` tokens.
    fn request(session: &str, person: &str, model: &str, input: i64, output: i64) -> Value {
        record(
            "api_request",
            session,
            person,
            &[
                ("model", json!({"stringValue": model})),
                ("input_tokens", json!({"intValue": input.to_string()})),
                ("output_tokens", json!({"intValue": output.to_string()})),
            ],
        )
    }

    #[tokio::test]
    async fn a_read_by_person_adds_up_one_group_per_person_and_counts_conversations() {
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
        let mut first = prompts(&[("s1", "ana"), ("s1", "ana"), ("s2", "ana")]);
        first.extend([
            request("s1", "ana", "claude-sonnet-4-5", 1_000, 100),
            request("s2", "ana", "claude-sonnet", 50, 0),
            record(
                "tool_result",
                "s1",
                "ana",
                &[
                    ("tool_name", json!({"stringValue": "Bash"})),
                    ("success", json!({"stringValue": "false"})),
                ],
            ),
        ]);
        write.append(rows(first)).await.unwrap();
        write
            .append(rows(prompts(&[("s2", "ana"), ("s3", "ana"), ("s4", "bo")])))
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

        let groups = &read["groups"];
        assert!(groups.get("model").is_none() && groups.get("kind").is_none());
        let people = groups["user_id"].as_array().unwrap();
        let ana = people.iter().position(|p| p == "ana").unwrap();
        let bo = people.iter().position(|p| p == "bo").unwrap();
        assert_eq!(people.len(), 2, "a group per person, its models added up");
        let of = |column: &str, at: usize| groups[column][at].as_f64().unwrap();
        for (column, ana_count, bo_count) in [
            ("rows", 8.0, 1.0),
            ("agent_runs", 5.0, 1.0),
            ("llm_calls", 2.0, 0.0),
            ("tool_calls", 1.0, 0.0),
            ("tool_failures", 1.0, 0.0),
            ("errors", 1.0, 0.0),
            ("unpriced_tokens", 50.0, 0.0),
        ] {
            assert_eq!(
                (of(column, ana), of(column, bo)),
                (ana_count, bo_count),
                "{column}"
            );
        }
        let priced = Tokens {
            input: 1_000,
            output: 100,
            cache_read: 0,
            cache_write: 0,
        };
        let cost = estimate(Some("claude-sonnet-4-5"), priced).unwrap();
        assert!((of(ESTIMATED_COST, ana) - cost).abs() < 1e-9);
        assert_eq!(of(ESTIMATED_COST, bo), 0.0);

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
