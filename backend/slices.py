"""Cutting Arrow tables into pieces a single write accepts."""

from __future__ import annotations

from collections.abc import Iterator

import numpy as np
import pyarrow as pa
import pyarrow.compute as pc

# A segment holds at most 128 MiB and 2^24 values; an append through hosted ScanDAL at most
# 64 MiB of Arrow IPC. `nbytes` overstates the IPC body, so slices sized by it stay under both.
MAX_BYTES = 64 * 1024 * 1024
MAX_VALUES = 1 << 24
# ScanDAL takes each Arrow record batch only within 64 MiB and 1,000,000 rows, measured by the
# buffers the batch holds, which for a slice are its parent's whole buffers.
RECORD_BATCH_BYTES = 16 * 1024 * 1024


def slices(table: pa.Table, max_bytes: int = MAX_BYTES, max_values: int = MAX_VALUES) -> Iterator[pa.Table]:
    """`table` in order, as slices of at most `max_bytes` and `max_values` each."""
    if table.num_rows == 0:
        return
    per_row = max(1, table.nbytes // table.num_rows)
    step = max(1, min(max_bytes // per_row, max_values // max(1, table.num_columns)))
    for offset in range(0, table.num_rows, step):
        yield table.slice(offset, step)


def record_batches(table: pa.Table, max_bytes: int = RECORD_BATCH_BYTES) -> pa.Table:
    """`table` as record batches of at most `max_bytes` each (a larger row gets one of its own),
    each copied into its own buffers, for a write that takes them as one stream, such as one
    ingested segment. Rows are measured one by one: their sizes vary by orders of magnitude."""
    sizes = _row_bytes(table)
    cuts, total = [0], 0
    for row, size in enumerate(sizes.tolist()):
        if total and total + size > max_bytes:
            cuts.append(row)
            total = 0
        total += size
    cuts.append(table.num_rows)
    batches = []
    for start, end in zip(cuts, cuts[1:], strict=False):
        batches.extend(table.take(np.arange(start, end)).to_batches())
    return pa.Table.from_batches(batches, table.schema)


def _row_bytes(table: pa.Table) -> np.ndarray:
    """Each row's bytes: its variable-width values exactly, every other column's average."""
    sizes = np.zeros(table.num_rows, np.int64)
    for column in table.columns:
        if pa.types.is_string(column.type) or pa.types.is_binary(column.type):
            sizes += pc.binary_length(column).fill_null(0).to_numpy() + 4
        else:
            sizes += column.nbytes // max(1, table.num_rows) + 1
    return sizes
