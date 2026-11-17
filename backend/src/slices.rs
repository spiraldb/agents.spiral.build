//! Cutting rows into the pieces one write accepts.

use anyhow::Result;
use arrow_array::cast::AsArray;
use arrow_array::{Array, RecordBatch, UInt32Array};
use arrow_schema::DataType;
use arrow_select::take::take_record_batch;

use crate::arrow_util::array_bytes;

/// The most a batch of the replay holds, in bytes. A segment holds at most 128 MiB, and an append
/// through hosted ScanDAL at most 64 MiB of Arrow IPC; the byte count overstates the IPC body.
pub const MAX_BYTES: usize = 64 * 1024 * 1024;
/// ScanDAL takes each Arrow record batch only within 64 MiB and 1,000,000 rows, measured by the
/// buffers the batch holds, which for a slice are its parent's whole buffers.
pub const RECORD_BATCH_BYTES: usize = 16 * 1024 * 1024;

/// `rows` as record batches of at most `max_bytes` each (a larger row gets one of its own), each
/// copied into its own buffers, for a write that takes them as one stream, such as one ingested
/// segment. Rows are measured one by one: their sizes vary by orders of magnitude.
pub fn record_batches(rows: &RecordBatch, max_bytes: usize) -> Result<Vec<RecordBatch>> {
    let sizes = row_bytes(rows);
    let mut cuts = vec![0];
    let mut total = 0;
    for (row, size) in sizes.iter().enumerate() {
        if total != 0 && total + size > max_bytes {
            cuts.push(row);
            total = 0;
        }
        total += size;
    }
    cuts.push(rows.num_rows());
    cuts.windows(2)
        .filter(|cut| cut[1] > cut[0])
        .map(|cut| {
            let indices = UInt32Array::from_iter_values(cut[0] as u32..cut[1] as u32);
            Ok(take_record_batch(rows, &indices)?)
        })
        .collect()
}

/// Each row's bytes: its variable-width values exactly, every other column's average.
fn row_bytes(rows: &RecordBatch) -> Vec<usize> {
    let count = rows.num_rows();
    let mut sizes = vec![0usize; count];
    for column in rows.columns() {
        match column.data_type() {
            DataType::Utf8 => {
                let values = column.as_string::<i32>();
                for (i, size) in sizes.iter_mut().enumerate() {
                    *size += if values.is_valid(i) {
                        values.value_length(i) as usize
                    } else {
                        0
                    } + 4;
                }
            }
            DataType::Binary => {
                let values = column.as_binary::<i32>();
                for (i, size) in sizes.iter_mut().enumerate() {
                    *size += if values.is_valid(i) {
                        values.value_length(i) as usize
                    } else {
                        0
                    } + 4;
                }
            }
            _ => {
                let average = array_bytes(column.as_ref()) / count.max(1) + 1;
                for size in &mut sizes {
                    *size += average;
                }
            }
        }
    }
    sizes
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::{Int64Array, StringArray};
    use arrow_schema::{Field, Schema};

    use super::*;

    #[test]
    fn cuts_by_row_size_and_gives_a_large_row_its_own_batch() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("text", DataType::Utf8, true),
            Field::new("n", DataType::Int64, false),
        ]));
        let texts = StringArray::from(vec![
            Some("a".repeat(40)),
            Some("b".repeat(40)),
            Some("c".repeat(500)),
            None,
            Some("d".repeat(10)),
        ]);
        let rows = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(texts),
                Arc::new(Int64Array::from(vec![1, 2, 3, 4, 5])),
            ],
        )
        .unwrap();
        let batches = record_batches(&rows, 100).unwrap();
        let counts: Vec<usize> = batches.iter().map(RecordBatch::num_rows).collect();
        assert_eq!(counts, vec![1, 1, 1, 2]);
    }
}
