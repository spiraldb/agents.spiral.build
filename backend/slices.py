"""Cutting Arrow tables into pieces a single write accepts."""

from __future__ import annotations

from collections.abc import Iterator

import pyarrow as pa

# A segment holds at most 128 MiB and 2^24 values; an append through hosted ScanDAL at most
# 64 MiB of Arrow IPC. `nbytes` overstates the IPC body, so slices sized by it stay under both.
MAX_BYTES = 64 * 1024 * 1024
MAX_VALUES = 1 << 24


def slices(table: pa.Table, max_bytes: int = MAX_BYTES, max_values: int = MAX_VALUES) -> Iterator[pa.Table]:
    """`table` in order, as slices of at most `max_bytes` and `max_values` each."""
    if table.num_rows == 0:
        return
    per_row = max(1, table.nbytes // table.num_rows)
    step = max(1, min(max_bytes // per_row, max_values // max(1, table.num_columns)))
    for offset in range(0, table.num_rows, step):
        yield table.slice(offset, step)
