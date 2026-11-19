"""Build `observations_pool`: the SWE-chat sessions the replay plays, all lasting the same time.

    build_pool.py build [--source PARQUET] [--out PARQUET] [--minutes N]   # pick and time the sessions
    build_pool.py load --project ID [--replace]                             # that Parquet as the table

The replay plays as many sessions at once as it is asked for, each a session of the pool from
start to end (see `backend/src/engine.rs`). Every session of the pool lasts `--minutes`: every
time since the session's first event is multiplied by the minutes over the session's own length,
so its events keep their order and their share of the session. The pool holds the sessions of
MIN_ROWS to MAX_ROWS events, so sessions differ in how many events they bring in those minutes, that
lasted MIN_MINUTES to MAX_MINUTES: with the default 30 minutes, the middle of that range, no
session plays more than twice as fast or as slow as it happened, and its pace stays a person's
and an agent's.

Every timestamp holds the time since its session's first event, from the Unix epoch, and
`pool_session` numbers the sessions from 0 in the order they started. A subagent's messages are
rows of its parent session, so a session and its subagents stay together.

`build` reads the Parquet that `copy_source.py export` writes, and sorts on disk, under
data/duckdb/.
"""

from __future__ import annotations

import argparse
from pathlib import Path

import duckdb
import pyarrow as pa
import pyarrow.parquet as pq
import spiral

from copy_source import DATA, append
from settings import BRANCH, SOURCE, add_project_arguments, client, log, root_names
from slices import slices

POOL = "observations_pool"
POOL_SESSION = "pool_session"
MIN_ROWS, MAX_ROWS = 100, 800
MIN_MINUTES, MAX_MINUTES = 15, 60
SESSION_MINUTES = 30
TIME_COLUMNS = ["start_time", "end_time", "completion_start_time", "observed_time"]
PUBLISH_ATTEMPTS = 5


def build(source: Path, out: Path, minutes: float) -> None:
    con = duckdb.connect()
    (DATA / "duckdb").mkdir(parents=True, exist_ok=True)
    con.execute(f"SET temp_directory = '{DATA / 'duckdb'}'")
    source_sql = f"read_parquet('{source}', file_row_number = true)"
    con.execute(f"""
        CREATE TEMP TABLE sessions AS
        WITH sizes AS (
            SELECT session_id, count(*) AS rows, epoch_ns(min(observed_time)) AS first,
                epoch_ns(max(observed_time)) - epoch_ns(min(observed_time)) AS length
            FROM {source_sql} WHERE session_id IS NOT NULL AND observed_time IS NOT NULL
            GROUP BY session_id
        )
        SELECT session_id, first, {minutes * 60e9} / length AS factor,
            row_number() OVER (ORDER BY first, session_id) - 1 AS {POOL_SESSION}
        FROM sizes
        WHERE rows BETWEEN {MIN_ROWS} AND {MAX_ROWS}
            AND length BETWEEN {MIN_MINUTES * 60 * 10**9} AND {MAX_MINUTES * 60 * 10**9}
    """)
    count, rows = con.execute(f"""
        SELECT count(DISTINCT s.session_id), count(*)
        FROM {source_sql} src JOIN sessions s USING (session_id) WHERE src.observed_time IS NOT NULL
    """).fetchone()
    log(
        f"{count:,} sessions of {MIN_ROWS}-{MAX_ROWS} rows over {MIN_MINUTES}-{MAX_MINUTES} min: {rows:,} rows, "
        f"each now lasting {minutes:g} min"
    )
    # A time far from its session's events, such as a start_time at the epoch, stays within range;
    # `least` and `greatest` skip NULLs, so a missing time is kept missing first.
    scaled = {
        name: f"CASE WHEN src.{name} IS NOT NULL THEN "
        f"least(greatest((epoch_ns(src.{name}) - s.first) * s.factor, -9e18), 9e18)::BIGINT END"
        for name in TIME_COLUMNS
    }
    times = ", ".join(f"make_timestamp_ns({scaled[name]}) AS {name}" for name in TIME_COLUMNS)
    con.execute(f"""
        COPY (
            SELECT src.* EXCLUDE (file_row_number, {", ".join(TIME_COLUMNS)}, duration_ns), {times},
                coalesce({scaled["end_time"]} - {scaled["start_time"]}, round(src.duration_ns * s.factor)::BIGINT)
                    AS duration_ns,
                s.{POOL_SESSION}
            FROM {source_sql} src JOIN sessions s USING (session_id)
            WHERE src.observed_time IS NOT NULL
            ORDER BY s.{POOL_SESSION}, src.observed_time, src.file_row_number
        ) TO '{out}' (FORMAT parquet, ROW_GROUP_SIZE 50000, COMPRESSION zstd)
    """)
    log(f"wrote {pq.ParquetFile(out).metadata.num_rows:,} rows to {out}")


def load(project_id: str, source: Path, pool: Path, replace: bool) -> None:
    """Create the table from `pool`, with `source`'s columns and types plus the pool session."""
    schema = pq.read_schema(source).append(pa.field(POOL_SESSION, pa.int64(), nullable=False))
    spiral_client = client()
    project = spiral_client.project(project_id)
    head = project.branch(BRANCH)
    exists = POOL in set(root_names(spiral_client, project_id, head.commit_id))
    if exists and not replace:
        raise SystemExit(f"{project_id} already has {POOL}; pass --replace to rebuild it")
    parquet = pq.ParquetFile(pool)
    writer = project.table_writer(schema)
    rows = 0
    for group in range(parquet.num_row_groups):
        table = parquet.read_row_group(group).select(schema.names).cast(schema)
        for part in slices(table):
            append(writer, part)
        rows += table.num_rows
        log(f"  {rows:,} / {parquet.metadata.num_rows:,} rows")
    written = writer.finish()
    # Folds publish to the branch while the rows upload: a commit that finds it moved starts again
    # from the new head.
    for attempt in range(1, PUBLISH_ATTEMPTS + 1):
        head = project.branch(BRANCH)
        commit = head.commit(f"Load {POOL}: {rows:,} rows")
        if exists:
            commit.drop_table(head.table(POOL))
        commit.create_table(POOL, written)
        try:
            published = commit.publish()
            break
        except spiral.BranchMoved:
            if attempt == PUBLISH_ATTEMPTS:
                raise
            log(f"  {BRANCH} moved; publishing again ({attempt}/{PUBLISH_ATTEMPTS})")
    log(f"loaded {POOL}: {rows:,} rows in commit {published.commit_id}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    for name, help in (("build", "pick the pool's sessions from the export"), ("load", "create the table")):
        command = commands.add_parser(name, help=help)
        command.add_argument("--source", type=Path, default=DATA / f"{SOURCE}.parquet")
        command.add_argument("--out", type=Path, default=DATA / f"{POOL}.parquet")
        if name == "build":
            command.add_argument("--minutes", type=float, default=SESSION_MINUTES, help="how long every session lasts")
        if name == "load":
            add_project_arguments(command)
            command.add_argument("--replace", action="store_true", help=f"drop an existing {POOL} first")
    args = parser.parse_args()
    if args.command == "build":
        build(args.source, args.out, args.minutes)
    else:
        load(args.project, args.source, args.out, args.replace)


if __name__ == "__main__":
    main()
