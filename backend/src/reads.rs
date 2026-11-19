//! The app's reads of `observations_live`, run with the signed-in user's own credential.
//!
//! The browser holds no Spiral token, so the backend scans for it. Each route reads one table
//! version and returns columns as JSON, with times in milliseconds since the epoch.
//!
//! `/api/live/rows` returns what the table gained since a row ID: every fold gives the rows it
//! appends row IDs above all earlier rows, so a reader that remembers the newest row ID it read
//! sees each row once. Within the new rows it returns one aggregate per session, the prompt and
//! title rows, and the newest rows of a recent window, all of rows observed in that window: the
//! table holds every session the replay ever played. A session that began before the window
//! brings only its rows in it.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use arrow_array::cast::AsArray;
use arrow_array::types::{Int64Type, UInt64Type};
use arrow_array::{Array, BooleanArray, RecordBatch, StringArray};
use arrow_cast::display::{ArrayFormatter, FormatOptions};
use arrow_schema::DataType;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use prost::Message as _;
use serde_json::{Map, Number, Value, json};
use spiral::emit::{
    Aggregate, AggregateFunction, ColumnAggregate, Emit, NamedAggregate, SortKey, TopK,
};
use spiral::expr::{self, Expr};
use spiral::{Expression, NamedExpression, ScanOptions, Table};

use crate::arrow_util::{column, read_all, row_ids, strings, without};
use crate::log;
use crate::outcomes::{outcomes, session_outcome};
use crate::platform::{BRANCH, LIVE};
use crate::server::{ApiError, AppState, query_int};

const ROW_ID: &str = "_row_id";
const MAX_SESSIONS: u32 = 100_000;
/// The most rows of the window a read returns, the newest: at thousands of sessions a window
/// holds millions. Folds append rows above all earlier row IDs, so they are the last row IDs.
const MAX_EVENTS: u64 = 200_000;
/// How much of a prompt a read returns. The app names a session by the first line of its first
/// prompt, and tells harness context from what the user asked by how a prompt starts; prompts run
/// to tens of kilobytes, and Cloud Run sends at most 32 MiB in a response.
const PROMPT_CHARS: usize = 600;

/// A table as JSON columns, timestamps as milliseconds since the epoch.
pub fn json_columns(batch: &RecordBatch) -> Result<Value> {
    let mut columns = Map::new();
    for (field, values) in batch.schema().fields().iter().zip(batch.columns()) {
        columns.insert(
            field.name().clone(),
            Value::Array(json_values(values.as_ref())?),
        );
    }
    Ok(Value::Object(columns))
}

fn or_null(valid: bool, value: impl FnOnce() -> Value) -> Value {
    if valid { value() } else { Value::Null }
}

fn json_values(array: &dyn Array) -> Result<Vec<Value>> {
    let count = array.len();
    let valid = |i: usize| array.is_valid(i);
    Ok(match array.data_type() {
        DataType::Null => vec![Value::Null; count],
        DataType::Timestamp(..) => {
            let values = arrow_cast::cast(array, &DataType::Int64)?;
            let values = values.as_primitive::<Int64Type>();
            (0..count)
                .map(|i| or_null(valid(i), || json!(values.value(i) / 1_000_000)))
                .collect()
        }
        DataType::Boolean => {
            let values = array.as_boolean();
            (0..count)
                .map(|i| or_null(valid(i), || json!(values.value(i))))
                .collect()
        }
        DataType::UInt64 => {
            let values = array.as_primitive::<UInt64Type>();
            (0..count)
                .map(|i| or_null(valid(i), || json!(values.value(i))))
                .collect()
        }
        data_type if data_type.is_integer() => {
            let values = arrow_cast::cast(array, &DataType::Int64)?;
            let values = values.as_primitive::<Int64Type>();
            (0..count)
                .map(|i| or_null(valid(i), || json!(values.value(i))))
                .collect()
        }
        data_type if data_type.is_floating() => {
            let values = arrow_cast::cast(array, &DataType::Float64)?;
            let values = values.as_primitive::<arrow_array::types::Float64Type>();
            (0..count)
                .map(|i| {
                    valid(i)
                        .then(|| Number::from_f64(values.value(i)).map(Value::Number))
                        .flatten()
                        .unwrap_or(Value::Null)
                })
                .collect()
        }
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
            let values = arrow_cast::cast(array, &DataType::Utf8)?;
            let values = values.as_string::<i32>();
            (0..count)
                .map(|i| or_null(valid(i), || json!(values.value(i))))
                .collect()
        }
        _ => {
            let formatter = ArrayFormatter::try_new(array, &FormatOptions::default())?;
            (0..count)
                .map(|i| or_null(valid(i), || json!(formatter.value(i).to_string())))
                .collect()
        }
    })
}

pub(crate) fn expression(tree: Expr) -> Result<Expression> {
    Expression::try_from(tree).map_err(|error| anyhow!("{error}"))
}

pub(crate) fn named(name: &str, tree: Expr) -> Result<NamedExpression> {
    Ok(NamedExpression::new(name, expression(tree)?))
}

pub(crate) fn top_by(column: &str, descending: bool) -> Emit {
    Emit::TopK(TopK {
        k: 1,
        keys: vec![SortKey {
            column: column.to_owned(),
            descending: Some(descending),
            nulls_first: None,
        }],
    })
}

/// A non-null nanosecond timestamp literal, which `spiral::expr` has no builder for: the Vortex
/// `vortex.timestamp` extension over `i64`, with no time zone.
pub(crate) fn timestamp_literal(nanos: i64) -> Result<Expr> {
    #[derive(Clone, PartialEq, prost::Message)]
    struct ExprProto {
        #[prost(string, tag = "1")]
        id: String,
        #[prost(message, repeated, tag = "2")]
        children: Vec<ExprProto>,
        #[prost(bytes = "vec", optional, tag = "3")]
        metadata: Option<Vec<u8>>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct LiteralOpts {
        #[prost(message, optional, tag = "1")]
        value: Option<Scalar>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct Scalar {
        #[prost(message, optional, tag = "1")]
        dtype: Option<DType>,
        #[prost(message, optional, tag = "2")]
        value: Option<ScalarValue>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct ScalarValue {
        #[prost(sint64, optional, tag = "3")]
        int64_value: Option<i64>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct DType {
        #[prost(message, optional, tag = "3")]
        primitive: Option<Primitive>,
        #[prost(message, optional, boxed, tag = "9")]
        extension: Option<Box<Extension>>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct Primitive {
        #[prost(int32, tag = "1")]
        ptype: i32,
        #[prost(bool, tag = "2")]
        nullable: bool,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct Extension {
        #[prost(string, tag = "1")]
        id: String,
        #[prost(message, optional, tag = "2")]
        storage_dtype: Option<DType>,
        #[prost(bytes = "vec", optional, tag = "3")]
        metadata: Option<Vec<u8>>,
    }
    const I64: i32 = 7;
    let storage = DType {
        primitive: Some(Primitive {
            ptype: I64,
            nullable: false,
        }),
        extension: None,
    };
    let options = LiteralOpts {
        value: Some(Scalar {
            dtype: Some(DType {
                primitive: None,
                extension: Some(Box::new(Extension {
                    id: "vortex.timestamp".to_owned(),
                    storage_dtype: Some(storage),
                    // Nanoseconds (unit 0), then a zero-length time zone.
                    metadata: Some(vec![0, 0, 0]),
                })),
            }),
            value: Some(ScalarValue {
                int64_value: Some(nanos),
            }),
        }),
    };
    let literal = ExprProto {
        id: "vortex.literal".to_owned(),
        children: Vec::new(),
        metadata: Some(options.encode_to_vec()),
    };
    Ok(Expr::decode(literal.encode_to_vec().as_slice())?)
}

/// The newest row ID at or after `start` among the rows observed since `since_ms`, or None when
/// there is none. The newest rows are those of the last fold, which arrived last: the time filter
/// skips every older fold's files, which a first read would otherwise scan to the table's start.
async fn newest_row(table: &Table, start: u64, since_ms: i64) -> Result<Option<u64>> {
    let scan = table
        .scan(ScanOptions {
            columns: Some(vec!["batch_seq".to_owned()]),
            filter: Some(expression(observed_since(since_ms)?)?),
            row_id_column: Some(ROW_ID.to_owned()),
            row_ids: row_ids(start..u64::MAX),
            emit: Some(top_by(ROW_ID, true)),
            ..ScanOptions::default()
        })
        .await?;
    let top = read_all(scan).await?;
    let ids = arrow_cast::cast(column(&top, ROW_ID)?, &DataType::UInt64)?;
    let ids = ids.as_primitive::<UInt64Type>();
    Ok((!ids.is_empty() && ids.is_valid(0)).then(|| ids.value(0)))
}

/// Rows observed at or after `since_ms`; the filter skips older folds' files by their statistics.
pub(crate) fn observed_since(since_ms: i64) -> Result<Expr> {
    Ok(expr::gt_eq(
        expr::col("observed_time"),
        timestamp_literal(since_ms.wrapping_mul(1_000_000))?,
    ))
}

async fn sessions(table: &Table, rows: Range<u64>, since_ms: i64) -> Result<RecordBatch> {
    let projection = vec![
        named("session_id", expr::col("session_id"))?,
        named("replay_pass", expr::col("replay_pass"))?,
        named("source_session_id", expr::col("source_session_id"))?,
        named("parent_session_id", expr::col("parent_session_id"))?,
        named("scope_name", expr::col("scope_name"))?,
        named("service_name", expr::col("service_name"))?,
        named("provided_model_name", expr::col("provided_model_name"))?,
        named("repo_id", expr::col("repo_id"))?,
        named("user_id", expr::col("user_id"))?,
        named("observed_time", expr::col("observed_time"))?,
        named("is_tool", expr::eq(expr::col("type"), expr::lit("TOOL")))?,
        named(
            "is_turn",
            expr::eq(expr::col("name"), expr::lit("assistant_response")),
        )?,
        named("input_tokens", expr::col("input_tokens"))?,
        named("output_tokens", expr::col("output_tokens"))?,
    ];
    let aggregate =
        |name: &str, function: fn(ColumnAggregate) -> AggregateFunction, column: &str| {
            NamedAggregate {
                name: name.to_owned(),
                function: function(ColumnAggregate {
                    column: column.to_owned(),
                }),
            }
        };
    let aggregates = vec![
        aggregate("replay_pass", AggregateFunction::Max, "replay_pass"),
        aggregate(
            "source_session_id",
            AggregateFunction::Max,
            "source_session_id",
        ),
        aggregate(
            "parent_session_id",
            AggregateFunction::Max,
            "parent_session_id",
        ),
        // A subagent's rows name its type in `scope_name`; other rows leave it null.
        aggregate("agent_type", AggregateFunction::Max, "scope_name"),
        // A session's rows name one harness, or "unknown", which sorts after every name.
        aggregate("harness", AggregateFunction::Min, "service_name"),
        aggregate("model", AggregateFunction::Max, "provided_model_name"),
        aggregate("repo_id", AggregateFunction::Max, "repo_id"),
        aggregate("user_id", AggregateFunction::Max, "user_id"),
        aggregate(
            "first_observed_time",
            AggregateFunction::Min,
            "observed_time",
        ),
        aggregate(
            "last_observed_time",
            AggregateFunction::Max,
            "observed_time",
        ),
        aggregate("tool_calls", AggregateFunction::Sum, "is_tool"),
        aggregate("llm_turns", AggregateFunction::Sum, "is_turn"),
        aggregate("input_tokens", AggregateFunction::Sum, "input_tokens"),
        aggregate("output_tokens", AggregateFunction::Sum, "output_tokens"),
    ];
    let scan = table
        .scan(ScanOptions {
            projection: Some(projection),
            filter: Some(expression(observed_since(since_ms)?)?),
            row_ids: row_ids(rows),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates,
                groups: vec!["session_id".to_owned()],
                max_groups: Some(MAX_SESSIONS),
            })),
            ..ScanOptions::default()
        })
        .await?;
    let rows = read_all(scan).await?;
    // Sessions past the cap fold into one row without a session; it names no session to show.
    let other = column(&rows, spiral::scandal::emit::OTHER_COLUMN)?.as_boolean();
    let keep: BooleanArray = (0..other.len())
        .map(|i| Some(other.is_valid(i) && !other.value(i)))
        .collect();
    Ok(arrow_select::filter::filter_record_batch(&rows, &keep)?)
}

async fn texts(table: &Table, rows: Range<u64>, since_ms: i64) -> Result<RecordBatch> {
    let filter = expr::and(
        observed_since(since_ms)?,
        expr::or(
            expr::eq(expr::col("name"), expr::lit("user_prompt")),
            expr::eq(expr::col("name"), expr::lit("ai_title")),
        ),
    );
    let scan = table
        .scan(ScanOptions {
            columns: Some(
                [
                    "session_id",
                    "session_seq",
                    "name",
                    "prompt_text",
                    "ai_title",
                ]
                .map(str::to_owned)
                .to_vec(),
            ),
            filter: Some(expression(filter)?),
            row_ids: row_ids(rows),
            ..ScanOptions::default()
        })
        .await?;
    with_prompts_cut(&read_all(scan).await?)
}

/// `texts` with each prompt cut to its first `PROMPT_CHARS` characters.
fn with_prompts_cut(texts: &RecordBatch) -> Result<RecordBatch> {
    let index = texts.schema().index_of("prompt_text")?;
    let prompts = strings(texts.column(index).as_ref())?;
    let cut: StringArray = prompts
        .iter()
        .map(|prompt| {
            prompt.map(|prompt| {
                prompt
                    .char_indices()
                    .nth(PROMPT_CHARS)
                    .map_or(prompt, |(end, _)| &prompt[..end])
            })
        })
        .collect();
    let mut columns = texts.columns().to_vec();
    columns[index] = Arc::new(cut);
    Ok(RecordBatch::try_new(texts.schema(), columns)?)
}

/// The rows of `rows` observed since `since_ms`.
async fn recent(table: &Table, rows: Range<u64>, since_ms: i64) -> Result<RecordBatch> {
    let scan = table
        .scan(ScanOptions {
            columns: Some(
                [
                    "session_id",
                    "observed_time",
                    "type",
                    "name",
                    "event_name",
                    "input_tokens",
                    "output_tokens",
                ]
                .map(str::to_owned)
                .to_vec(),
            ),
            filter: Some(expression(observed_since(since_ms)?)?),
            row_ids: row_ids(rows),
            row_id_column: Some(ROW_ID.to_owned()),
            ..ScanOptions::default()
        })
        .await?;
    read_all(scan).await
}

pub(crate) async fn live_table(state: &AppState, headers: &HeaderMap) -> Result<Table, ApiError> {
    let caller = state.auth.caller(headers)?;
    let client = state.auth.client(&caller)?;
    let project = client
        .project(&state.config.platform.project)
        .map_err(|_| ApiError::new(404, format!("{LIVE} is not readable")))?;
    project
        .table(BRANCH, LIVE)
        .await
        .map_err(|_| ApiError::new(404, format!("{LIVE} is not readable")))
}

/// `work`'s result and how long it took.
async fn timed<T>(work: impl Future<Output = Result<T>>) -> Result<(T, Duration)> {
    let started = Instant::now();
    Ok((work.await?, started.elapsed()))
}

/// What `observations_live` gained after row ID `after`, unless its version is `version`.
pub async fn live_rows(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let after = query_int(&query, "after", 0)?.max(0) as u64;
    let since_ms = query_int(&query, "since_ms", 0)?;
    let version = query.get("version").cloned().unwrap_or_default();
    let table = live_table(&state, &headers).await?;
    let version_id = table.identity().version_id.to_string();
    if version_id == version {
        return Ok(Json(json!({"version": version, "unchanged": true})));
    }
    let Some(newest) = newest_row(&table, after, since_ms)
        .await
        .map_err(ApiError::internal)?
    else {
        return Ok(Json(json!({"version": version_id, "newestRow": null})));
    };
    let rows = after..newest + 1;
    let newest_rows = rows.start.max((newest + 1).saturating_sub(MAX_EVENTS))..rows.end;
    let started = Instant::now();
    let (sessions, texts, events, outcomes) = tokio::try_join!(
        timed(sessions(&table, rows.clone(), since_ms)),
        timed(texts(&table, rows.clone(), since_ms)),
        timed(recent(&table, newest_rows, since_ms)),
        timed(outcomes(&table, rows, since_ms)),
    )
    .map_err(ApiError::internal)?;
    let scanned = started.elapsed();
    let body = json!({
        "version": version_id,
        "newestRow": newest,
        "sessions": json_columns(&sessions.0).map_err(ApiError::internal)?,
        "texts": json_columns(&texts.0).map_err(ApiError::internal)?,
        "events": json_columns(&events.0).map_err(ApiError::internal)?,
        "outcomes": outcomes.0,
    });
    // A first read covers the whole table; say where its time goes.
    if after == 0 {
        log!(
            "first read of {LIVE} through row {newest}: sessions {:.2}s ({} rows), texts {:.2}s ({}), \
             events {:.2}s ({}), outcomes {:.2}s; scans {:.2}s, JSON {:.2}s",
            sessions.1.as_secs_f64(),
            sessions.0.num_rows(),
            texts.1.as_secs_f64(),
            texts.0.num_rows(),
            events.1.as_secs_f64(),
            events.0.num_rows(),
            outcomes.1.as_secs_f64(),
            scanned.as_secs_f64(),
            (started.elapsed() - scanned).as_secs_f64(),
        );
    }
    Ok(Json(body))
}

/// One session's rows after row ID `after`; the bloom filter on `session_id` lets the scan skip
/// every file without the session.
pub async fn session_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let after = query_int(&query, "after", -1)?;
    let table = live_table(&state, &headers).await?;
    let read = async {
        let scan = table
            .scan(ScanOptions {
                columns: Some(
                    [
                        "session_seq",
                        "start_time",
                        "type",
                        "name",
                        "correlation_id",
                        "provided_model_name",
                        "input",
                        "output",
                    ]
                    .map(str::to_owned)
                    .to_vec(),
                ),
                filter: Some(expression(expr::eq(
                    expr::col("session_id"),
                    expr::lit(session_id.as_str()),
                ))?),
                row_ids: row_ids((after + 1).max(0) as u64..u64::MAX),
                row_id_column: Some(ROW_ID.to_owned()),
                ..ScanOptions::default()
            })
            .await?;
        let (rows, outcome) = tokio::try_join!(
            read_all(scan),
            session_outcome(&table, &session_id, (after + 1).max(0) as u64..u64::MAX),
        )?;
        let ids = arrow_cast::cast(column(&rows, ROW_ID)?, &DataType::UInt64)?;
        let through = arrow_arith_max(ids.as_primitive::<UInt64Type>());
        Ok::<_, anyhow::Error>(json!({
            "events": json_columns(&without(&rows, ROW_ID)?)?,
            "through": through,
            "outcome": outcome,
        }))
    };
    Ok(Json(read.await.map_err(ApiError::internal)?))
}

fn arrow_arith_max(ids: &arrow_array::UInt64Array) -> Option<u64> {
    ids.iter().flatten().max()
}

#[cfg(test)]
mod tests {
    use arrow_schema::{Field, Schema};

    use super::*;

    #[test]
    fn prompts_are_cut_at_a_character() {
        let long = "é".repeat(PROMPT_CHARS + 5);
        let texts = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "prompt_text",
                DataType::Utf8,
                true,
            )])),
            vec![Arc::new(StringArray::from(vec![
                Some(long.as_str()),
                Some("short"),
                None,
            ]))],
        )
        .unwrap();
        let cut = with_prompts_cut(&texts).unwrap();
        let prompts = cut.column(0).as_string::<i32>();
        assert_eq!(prompts.value(0).chars().count(), PROMPT_CHARS);
        assert_eq!(prompts.value(1), "short");
        assert!(prompts.is_null(2));
    }
}
