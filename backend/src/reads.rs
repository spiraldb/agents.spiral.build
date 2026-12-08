//! Reads of `events`: the demo as the app's installation, tenant Projects as the signed-in user.
//!
//! The browser holds no Spiral token, so the backend scans for it. Each route reads one table
//! version and returns columns as JSON, with times in milliseconds since the epoch.
//!
//! `/api/sessions/{id}/events` reads one session's rows; `live`, `sessions` and `insights`
//! read the rest.

use std::collections::HashMap;

use anyhow::{Result, anyhow};
use arrow_array::cast::AsArray;
use arrow_array::types::{Int64Type, UInt64Type};
use arrow_array::{Array, RecordBatch};
use arrow_cast::display::{ArrayFormatter, FormatOptions};
use arrow_schema::DataType;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use prost::Message as _;
use serde_json::{Map, Number, Value, json};
use spiral::emit::{Emit, SortKey, TopK};
use spiral::expr::{self, Expr};
use spiral::{Client, Expression, NamedExpression, ScanOptions, Table};

use crate::arrow_util::{column, read_all, row_ids, without};
use crate::outcomes::session_outcome;
use crate::platform::{BRANCH, LIVE};
use crate::projects::ProjectScope;
use crate::server::{ApiError, AppState, query_int};

pub(crate) const ROW_ID: &str = "_row_id";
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
pub(crate) async fn newest_row(table: &Table, start: u64, since_ms: i64) -> Result<Option<u64>> {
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

/// Table `name` of Project `project`, opened with the signed-in user's own credential: a 404 when
/// the user cannot read it.
pub(crate) async fn user_table(
    state: &AppState,
    headers: &HeaderMap,
    project: &str,
    name: &str,
) -> Result<Table, ApiError> {
    let caller = state.auth.caller(headers)?;
    let client = state.auth.client(&caller)?;
    open_table(&client, project, name).await
}

/// A page's table: shared demo reads use the server's installation; other Projects use the user.
pub(crate) async fn read_table(
    state: &AppState,
    headers: &HeaderMap,
    project: &str,
    name: &str,
) -> Result<Table, ApiError> {
    let client = state.auth.read_client(headers, project).await?;
    open_table(&client, project, name).await
}

async fn open_table(client: &Client, project: &str, name: &str) -> Result<Table, ApiError> {
    let project = client
        .project(project)
        .map_err(|_| ApiError::new(404, format!("{name} is not readable")))?;
    project
        .table(BRANCH, name)
        .await
        .map_err(|_| ApiError::new(404, format!("{name} is not readable")))
}

/// How long before a session's first event in the rollups its rows may start: the roller resumes
/// after the newest fold when it restarts, so a session that started in that gap shows a later
/// first event there than in `events`.
const ROLLUP_GAP_NS: i64 = 10 * 60 * 1_000_000_000;

/// The rows of session `session_id`, at or after `since_ns` when it is known. Every file of a fold
/// holds most live sessions, so neither statistics nor the bloom filter on `session_id` skip the
/// files of the session's own lifetime; the time bound skips every older fold's, and lets the scan
/// leave their manifests unopened.
pub(crate) fn in_session(session_id: &str, since_ns: Option<i64>) -> Result<Expr> {
    let session = expr::eq(expr::col("session_id"), expr::lit(session_id));
    Ok(match since_ns {
        Some(ns) => expr::and(
            session,
            expr::gt_eq(expr::col("observed_time"), timestamp_literal(ns)?),
        ),
        None => session,
    })
}

/// One session's rows after row ID `after`, bounded by the session's first event when the demo's
/// snapshot holds it.
pub async fn session_events(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Path((_, session_id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let after = query_int(&query, "after", -1)?;
    let table = read_table(&state, &headers, &scope.id, LIVE).await?;
    let since_ns = scope
        .is_demo
        .then(|| state.snapshot.first_event_at(&session_id))
        .flatten()
        .map(|ns| ns - ROLLUP_GAP_NS);
    let read = async {
        let scan = table
            .scan(ScanOptions {
                columns: Some(
                    [
                        "sequence",
                        "event_time",
                        "kind",
                        "event_name",
                        "tool_name",
                        "tool_call_id",
                        "tool_failed",
                        "model",
                        "prompt_text",
                        "response_text",
                        "tool_input",
                        "tool_output",
                    ]
                    .map(str::to_owned)
                    .to_vec(),
                ),
                filter: Some(expression(in_session(&session_id, since_ns)?)?),
                row_ids: row_ids((after + 1).max(0) as u64..u64::MAX),
                row_id_column: Some(ROW_ID.to_owned()),
                ..ScanOptions::default()
            })
            .await?;
        let (rows, outcome) = tokio::try_join!(
            read_all(scan),
            session_outcome(
                &table,
                in_session(&session_id, since_ns)?,
                (after + 1).max(0) as u64..u64::MAX
            ),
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
