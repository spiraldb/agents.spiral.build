"""Copy the start of the replay source from one project to another, through local Parquet.

    copy_source.py export [--rows N]      # from the hosted source project to data/
    copy_source.py load --project ID      # from data/ into a project of the current stack

`export` writes the first `--rows` rows of `observations_by_arrival` in arrival order, and the
`session_windows` of the sessions that start within them. Run it signed in to the stack that holds
the source (by default hosted `agent-traces-560644`), without a local stack's environment. `load`
creates both tables in `--project`, which must not have them yet. The Parquet files hold real
traces: they stay in `data/`, which git ignores.
"""

from __future__ import annotations

import argparse
from pathlib import Path

import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq
import spiral

from settings import BRANCH, SOURCE, WINDOWS, add_project_arguments, client, log, root_names
from slices import slices

DATA = Path(__file__).resolve().parent.parent / "data"
HOSTED_SOURCE_PROJECT = "agent-traces-560644"
CHUNK = 50_000


def export(project_id: str, rows: int) -> None:
    head = client().project(project_id).branch(BRANCH)
    source = head.table(SOURCE)
    total = sum(s.estimated_rows or (s.end - s.start) for s in source.scan(columns=["observed_time"]).splits())
    rows = min(rows, total)
    log(f"{project_id}/{SOURCE}: {total:,} rows; exporting the first {rows:,}")
    DATA.mkdir(exist_ok=True)
    writer = None
    try:
        for start in range(0, rows, CHUNK):
            part = source.scan(row_ids=[(start, min(rows, start + CHUNK))], row_id_column="_r").to_table()
            part = part.sort_by([("_r", "ascending")]).drop_columns(["_r"])
            if writer is None:
                writer = pq.ParquetWriter(DATA / f"{SOURCE}.parquet", part.schema)
            writer.write_table(part)
            log(f"  {start + part.num_rows:,} / {rows:,} rows")
    finally:
        if writer is not None:
            writer.close()
    observed = pq.read_table(DATA / f"{SOURCE}.parquet", columns=["observed_time"])["observed_time"]
    last_ns = pc.max(observed.cast(pa.int64())).as_py()
    windows = head.table(WINDOWS).scan().to_table()
    windows = windows.filter(pc.less_equal(windows["first_observed_time"].cast(pa.int64()), last_ns))
    pq.write_table(windows, DATA / f"{WINDOWS}.parquet")
    log(f"wrote {rows:,} observations and {windows.num_rows:,} session windows to {DATA}")


def append(writer: spiral.TableWriter, part: pa.Table) -> None:
    """Append `part`, halving it while the write rejects it as too large."""
    try:
        writer.append(part)
    except spiral.SpiralError as error:
        if "exceeds" not in str(error) or part.num_rows < 2:
            raise
        half = part.num_rows // 2
        append(writer, part.slice(0, half))
        append(writer, part.slice(half))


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
    load_parser = commands.add_parser("load", help="create the source tables in a project from data/")
    add_project_arguments(load_parser)
    args = parser.parse_args()
    if args.command == "export":
        export(args.from_project, args.rows)
    else:
        load(args.project)


if __name__ == "__main__":
    main()
