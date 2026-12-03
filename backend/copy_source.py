"""Copy the start of the replay source from one project to another, through local Parquet.

    copy_source.py export [--rows N]      # from the hosted source project to data/
    copy_source.py load --project ID      # from data/ into a project of the current stack

`export` writes the first `--rows` rows of `observations_by_arrival` in arrival order, and the
`session_windows` of the sessions that start within them. Run it signed in to the stack that holds
the source (by default hosted `agent-traces-recovery-545686`), without a local stack's environment. `load`
creates both tables in `--project`, which must not have them yet. The Parquet files hold real
traces: they stay in `data/`, which git ignores.
"""

from __future__ import annotations

import argparse
import time
from pathlib import Path

import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq
import spiral

from settings import BRANCH, SOURCE, WINDOWS, add_project_arguments, client, log, root_names
from slices import slices

DATA = Path(__file__).resolve().parent.parent / "data"
HOSTED_SOURCE_PROJECT = "agent-traces-recovery-545686"
CHUNK = 50_000


# The hosted source fails to decode `start_time` in about a thousand rows near row 10.6M ("RLE index
# out of bounds"). Rows around them have `start_time` equal to `observed_time` in 99.9% of cases.
UNREADABLE = "start_time"
SMALLEST_UNREADABLE = 1_000


def read_rows(source: spiral.Table, start: int, end: int) -> pa.Table:
    """Rows `start` to `end` of `source` in arrival order. Where `UNREADABLE` cannot be decoded,
    it takes `observed_time`'s values, in runs of at most `SMALLEST_UNREADABLE` rows."""
    try:
        part = source.scan(row_ids=[(start, end)], row_id_column="_r").to_table()
    except pa.ArrowInvalid as error:
        if end - start > SMALLEST_UNREADABLE:
            middle = (start + end) // 2
            return pa.concat_tables([read_rows(source, start, middle), read_rows(source, middle, end)])
        names = source.schema().names
        columns = [name for name in names if name != UNREADABLE]
        part = source.scan(row_ids=[(start, end)], columns=columns, row_id_column="_r").to_table()
        part = part.append_column(UNREADABLE, part["observed_time"]).select([*names, "_r"])
        log(f"  rows {start:,}..{end:,}: {UNREADABLE} is unreadable ({str(error)[:100]}); took observed_time")
    return part.sort_by([("_r", "ascending")]).drop_columns(["_r"])


def export(project_id: str, rows: int, out: Path = DATA) -> None:
    head = client().project(project_id).branch(BRANCH)
    source = head.table(SOURCE)
    total = sum(s.estimated_rows or (s.end - s.start) for s in source.scan(columns=["observed_time"]).splits())
    rows = min(rows, total)
    log(f"{project_id}/{SOURCE}: {total:,} rows; exporting the first {rows:,}")
    out.mkdir(parents=True, exist_ok=True)
    writer = None
    try:
        for start in range(0, rows, CHUNK):
            part = read_rows(source, start, min(rows, start + CHUNK))
            if writer is None:
                writer = pq.ParquetWriter(out / f"{SOURCE}.parquet", part.schema)
            writer.write_table(part)
            log(f"  {start + part.num_rows:,} / {rows:,} rows")
    finally:
        if writer is not None:
            writer.close()
    observed = pq.read_table(out / f"{SOURCE}.parquet", columns=["observed_time"])["observed_time"]
    last_ns = pc.max(observed.cast(pa.int64())).as_py()
    windows = head.table(WINDOWS).scan().to_table()
    windows = windows.filter(pc.less_equal(windows["first_observed_time"].cast(pa.int64()), last_ns))
    pq.write_table(windows, out / f"{WINDOWS}.parquet")
    log(f"wrote {rows:,} observations and {windows.num_rows:,} session windows to {out}")


APPEND_ATTEMPTS = 5


def append(writer: spiral.TableWriter, part: pa.Table) -> None:
    """Append `part`, halving it while the write rejects it as too large, and trying a failed upload
    again: a load of the whole source makes hundreds, and storage times out on the odd one. A
    failed append leaves nothing in the writer."""
    for attempt in range(1, APPEND_ATTEMPTS + 1):
        try:
            writer.append(part)
            return
        except spiral.SpiralError as error:
            if "exceeds" in str(error) and part.num_rows >= 2:
                half = part.num_rows // 2
                append(writer, part.slice(0, half))
                append(writer, part.slice(half))
                return
            if attempt == APPEND_ATTEMPTS:
                raise
            log(f"  append failed ({str(error)[:120]}); trying again ({attempt}/{APPEND_ATTEMPTS})")
            time.sleep(2**attempt)


def load(project_id: str) -> None:
    spiral_client = client()
    project = spiral_client.project(project_id)
    existing = set(root_names(spiral_client, project_id, project.branch(BRANCH).commit_id))
    if present := [name for name in (WINDOWS, SOURCE) if name in existing]:
        raise SystemExit(f"{project_id} already has {', '.join(present)}")
    for name in (WINDOWS, SOURCE):
        parquet = pq.ParquetFile(DATA / f"{name}.parquet")
        writer = project.table_writer(parquet.schema_arrow)
        rows = 0
        # Arrival order is RowID order, which the replay reads by.
        for group in range(parquet.num_row_groups):
            table = parquet.read_row_group(group)
            for part in slices(table):
                append(writer, part)
            rows += table.num_rows
        commit = project.branch(BRANCH).commit(f"Load {name}: {rows:,} rows")
        commit.create_table(name, writer.finish())
        log(f"loaded {name}: {rows:,} rows in commit {commit.publish().commit_id}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    export_parser = commands.add_parser("export", help="copy the source's first rows to data/")
    export_parser.add_argument("--from-project", default=HOSTED_SOURCE_PROJECT)
    export_parser.add_argument("--rows", type=int, default=200_000)
    export_parser.add_argument("--out", type=Path, default=DATA, help="the directory to write to (default: data/)")
    load_parser = commands.add_parser("load", help="create the source tables in a project from data/")
    add_project_arguments(load_parser)
    args = parser.parse_args()
    if args.command == "export":
        export(args.from_project, args.rows, args.out)
    else:
        load(args.project)


if __name__ == "__main__":
    main()
