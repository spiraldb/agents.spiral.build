//! Arrow helpers: plain value types, typed column access, and the bytes a slice references.

use std::ops::Range;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use arrow_array::cast::AsArray;
use arrow_array::types::Int64Type;
use arrow_array::{Array, ArrayRef, RecordBatch, StringArray, UInt32Array};
use arrow_buffer::bit_util::ceil;
use arrow_cast::cast;
use arrow_schema::{DataType, FieldRef, Schema, SchemaRef};
use arrow_select::take::take_record_batch;
use futures::TryStreamExt as _;
use spiral::Scan;

/// `data_type` with view-encoded strings and binaries as plain ones, which every kernel takes.
pub fn plain_type(data_type: &DataType) -> DataType {
    match data_type {
        DataType::Utf8View => DataType::Utf8,
        DataType::BinaryView => DataType::Binary,
        DataType::List(field) => DataType::List(plain_field(field)),
        DataType::ListView(field) => DataType::List(plain_field(field)),
        DataType::LargeList(field) => DataType::LargeList(plain_field(field)),
        DataType::LargeListView(field) => DataType::LargeList(plain_field(field)),
        DataType::FixedSizeList(field, size) => DataType::FixedSizeList(plain_field(field), *size),
        DataType::Struct(fields) => DataType::Struct(fields.iter().map(plain_field).collect()),
        other => other.clone(),
    }
}

fn plain_field(field: &FieldRef) -> FieldRef {
    Arc::new(
        field
            .as_ref()
            .clone()
            .with_data_type(plain_type(field.data_type())),
    )
}

/// `batch` with plain value types.
pub fn plain_batch(batch: &RecordBatch) -> Result<RecordBatch> {
    let schema = batch.schema();
    if schema
        .fields()
        .iter()
        .all(|field| plain_type(field.data_type()) == *field.data_type())
    {
        return Ok(batch.clone());
    }
    let fields: Vec<FieldRef> = schema.fields().iter().map(plain_field).collect();
    let columns = batch
        .columns()
        .iter()
        .zip(&fields)
        .map(|(column, field)| cast(column, field.data_type()).map_err(Into::into))
        .collect::<Result<Vec<_>>>()?;
    Ok(RecordBatch::try_new(
        Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone())),
        columns,
    )?)
}

/// Every batch a scan returns, as one batch with plain value types, each copied out as it
/// arrives. A few rows of a scan by row ID can reference the whole chunk decoded for them: view
/// strings point into its data buffers and sliced arrays keep its buffers, so a scan of many
/// small ranges would otherwise hold every chunk it touched until the end.
pub async fn read_compact(scan: Scan) -> Result<RecordBatch> {
    let schema = Arc::new(Schema::new_with_metadata(
        scan.schema()
            .fields()
            .iter()
            .map(plain_field)
            .collect::<Vec<FieldRef>>(),
        scan.schema().metadata().clone(),
    ));
    let mut stream = scan.into_stream();
    let mut batches = Vec::new();
    while let Some(batch) = stream.try_next().await? {
        let plain = plain_batch(&batch)?;
        let all = UInt32Array::from_iter_values(0..plain.num_rows() as u32);
        batches.push(take_record_batch(&plain, &all)?);
    }
    Ok(arrow_select::concat::concat_batches(&schema, &batches)?)
}

/// Every batch a scan returns, as one batch with plain value types.
pub async fn read_all(scan: Scan) -> Result<RecordBatch> {
    let schema = scan.schema();
    let batches: Vec<RecordBatch> = scan.into_stream().try_collect().await?;
    let batch = arrow_select::concat::concat_batches(&schema, &batches)?;
    plain_batch(&batch)
}

pub fn column<'a>(batch: &'a RecordBatch, name: &str) -> Result<&'a ArrayRef> {
    batch
        .column_by_name(name)
        .ok_or_else(|| anyhow!("no column {name}"))
}

/// A column's values as `i64`, such as timestamps in their unit since the epoch.
pub fn i64_values(array: &dyn Array) -> Result<Vec<Option<i64>>> {
    let values = cast(array, &DataType::Int64).context("cast to int64")?;
    Ok(values.as_primitive::<Int64Type>().iter().collect())
}

/// A column's values as strings.
pub fn strings(array: &dyn Array) -> Result<StringArray> {
    let values = cast(array, &DataType::Utf8).context("cast to utf8")?;
    Ok(values.as_string::<i32>().clone())
}

/// `batch` without the column `name`.
pub fn without(batch: &RecordBatch, name: &str) -> Result<RecordBatch> {
    let index = batch.schema().index_of(name)?;
    let mut batch = batch.clone();
    batch.remove_column(index);
    Ok(batch)
}

/// `batch`'s columns cast to `schema`, matched by name.
pub fn cast_to(batch: &RecordBatch, schema: &SchemaRef) -> Result<RecordBatch> {
    let columns = schema
        .fields()
        .iter()
        .map(|field| {
            let column = column(batch, field.name())?;
            cast(column, field.data_type())
                .with_context(|| format!("cast {} to {}", field.name(), field.data_type()))
        })
        .collect::<Result<Vec<_>>>()?;
    if batch.num_columns() != schema.fields().len() {
        let extra: Vec<&str> = batch
            .schema_ref()
            .fields()
            .iter()
            .map(|f| f.name().as_str())
            .filter(|name| schema.field_with_name(name).is_err())
            .collect();
        bail!("the rows have columns the table lacks: {extra:?}");
    }
    Ok(RecordBatch::try_new(Arc::clone(schema), columns)?)
}

/// The bytes the buffer ranges of `batch` reference, as pyarrow's `Table.nbytes` counts them.
pub fn batch_bytes(batch: &RecordBatch) -> usize {
    batch
        .columns()
        .iter()
        .map(|c| array_bytes(c.as_ref()))
        .sum()
}

/// The bytes the buffer ranges of `array` reference, accounting for its offset.
pub fn array_bytes(array: &dyn Array) -> usize {
    let len = array.len();
    let validity = if array.logical_nulls().is_some() || array.nulls().is_some() {
        ceil(len, 8)
    } else {
        0
    };
    validity
        + match array.data_type() {
            DataType::Null => 0,
            DataType::Boolean => ceil(len, 8),
            DataType::Utf8 => {
                let offsets = array.as_string::<i32>().value_offsets();
                (len + 1) * 4 + (offsets[len] - offsets[0]) as usize
            }
            DataType::LargeUtf8 => {
                let offsets = array.as_string::<i64>().value_offsets();
                (len + 1) * 8 + (offsets[len] - offsets[0]) as usize
            }
            DataType::Binary => {
                let offsets = array.as_binary::<i32>().value_offsets();
                (len + 1) * 4 + (offsets[len] - offsets[0]) as usize
            }
            DataType::LargeBinary => {
                let offsets = array.as_binary::<i64>().value_offsets();
                (len + 1) * 8 + (offsets[len] - offsets[0]) as usize
            }
            DataType::List(_) => {
                let list = array.as_list::<i32>();
                let offsets = list.value_offsets();
                let (start, end) = (offsets[0] as usize, offsets[len] as usize);
                (len + 1) * 4 + array_bytes(list.values().slice(start, end - start).as_ref())
            }
            DataType::LargeList(_) => {
                let list = array.as_list::<i64>();
                let offsets = list.value_offsets();
                let (start, end) = (offsets[0] as usize, offsets[len] as usize);
                (len + 1) * 8 + array_bytes(list.values().slice(start, end - start).as_ref())
            }
            DataType::Struct(_) => array
                .as_struct()
                .columns()
                .iter()
                .map(|c| array_bytes(c.as_ref()))
                .sum(),
            data_type => match data_type.primitive_width() {
                Some(width) => len * width,
                None => array.to_data().get_slice_memory_size().unwrap_or(0),
            },
        }
}

/// Scan options' row-ID ranges for one range.
pub fn row_ids(range: Range<u64>) -> Option<Vec<Range<u64>>> {
    Some(Vec::from([range]))
}
