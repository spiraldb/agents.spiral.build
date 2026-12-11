//! Reads of `events`: the demo as the app's installation, tenant Projects as the signed-in user.
//!
//! The browser holds no Spiral token, so the backend scans for it. Each route reads one table
//! version and returns columns as JSON, with times in milliseconds since the epoch.
//!
//! `activity`, `conversations` and `calls` build the pages' reads on these.

use anyhow::{Result, anyhow};
use arrow_array::cast::AsArray;
use arrow_array::types::{Int64Type, UInt64Type};
use arrow_array::{Array, RecordBatch};
use arrow_cast::display::{ArrayFormatter, FormatOptions};
use arrow_schema::DataType;
use axum::http::HeaderMap;
use prost::Message as _;
use serde_json::{Map, Number, Value, json};
use spiral::expr::Expr;
use spiral::{BranchHead, Client, Expression, NamedExpression, Table};

use crate::platform::BRANCH;
use crate::server::{ApiError, AppState};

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

/// How many splits an aggregate or top-k scan reads at once; the SDK reads 4. The newest rows
/// sit in many small fragments, a read each, so 4 lanes leave a page waiting on rounds of them,
/// and wider than this adds load on the shared ScanDAL replicas without reading faster.
pub(crate) const SCAN_LANES: usize = 16;

pub(crate) fn expression(tree: Expr) -> Result<Expression> {
    Expression::try_from(tree).map_err(|error| anyhow!("{error}"))
}

pub(crate) fn named(name: &str, tree: Expr) -> Result<NamedExpression> {
    Ok(NamedExpression::new(name, expression(tree)?))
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

/// Table `name` of Project `project` as the viewer reads it: the demo as the app's installation,
/// any other Project with the viewer's own credential. A 404 when the viewer cannot read it.
pub(crate) async fn read_table(
    state: &AppState,
    headers: &HeaderMap,
    project: &str,
    name: &str,
) -> Result<Table, ApiError> {
    let client = state.auth.read_client(headers, project).await?;
    open_table(&client, project, name).await
}

/// The head of `main` in Project `project` as the viewer reads it, as [`read_table`] reads its
/// tables. A 404 when the viewer cannot read it.
pub(crate) async fn read_head(
    state: &AppState,
    headers: &HeaderMap,
    project: &str,
) -> Result<BranchHead, ApiError> {
    let client = state.auth.read_client(headers, project).await?;
    let not_readable = |_| ApiError::new(404, format!("{project} is not readable"));
    client
        .project(project)
        .map_err(not_readable)?
        .branch(BRANCH)
        .await
        .map_err(not_readable)
}

/// Table `name` at `head`; a 404 when it is not there.
pub(crate) async fn table_at(head: &BranchHead, name: &str) -> Result<Table, ApiError> {
    head.table(name)
        .await
        .map_err(|_| ApiError::new(404, format!("{name} is not readable")))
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
