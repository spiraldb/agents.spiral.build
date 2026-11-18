"""Build `observations_replay`: the replay source in the order the replay plays it.

    build_replay.py build [--source PARQUET] [--out PARQUET]   # the exported source, sorted
    build_replay.py load --project ID [--replace]               # that Parquet as the project's table

SWE-chat sessions alternate bursts of agent work, where events come a second or so apart, with
pauses where the user was away: half the gaps between a session's events are under a second, but
the few over a minute hold about 92% of the time sessions last. The replay plays every gap as it
was up to MAX_GAP_NS, and every longer one as MAX_GAP_NS, so a session keeps its rhythm from start
to end while an overnight pause takes a minute.

The table is the replay as one lane plays it, from the Unix epoch on: sessions start in their
original order, SPACING apart, each with its pauses capped, and every timestamp holds the time the
lane reaches it. `replay_session_start` holds when the row's session starts. Rows are stored in
replay order, so the rows a lane plays in any stretch of time are one range of row IDs, and the
replayer reads them with a linear scan. SPACING keeps LANE_SESSIONS sessions going at once in a
lane on average; the replayer plays the table in as many lanes as the sessions it is asked for.

`build` reads the Parquet that `copy_source.py export` writes, and sorts on disk, under
data/duckdb/. Untimed rows are left out, as the replay never plays them, and a row without a
session is a session of its own.
"""

from __future__ import annotations

import argparse
from pathlib import Path

import duckdb
import pyarrow as pa
import pyarrow.parquet as pq

from copy_source import DATA, append
from settings import BRANCH, SOURCE, add_project_arguments, client, log, root_names
from slices import slices

REPLAY = "observations_replay"
SESSION_START = "replay_session_start"
MAX_GAP_NS = 60 * 10**9
LANE_SESSIONS = 25
TIME_COLUMNS = ["start_time", "end_time", "completion_start_time", "observed_time"]


def build(source: Path, out: Path) -> None:
    con = duckdb.connect()
    (DATA / "duckdb").mkdir(parents=True, exist_ok=True)
    con.execute(f"SET temp_directory = '{DATA / 'duckdb'}'")
    con.execute("SET preserve_insertion_order = false")
    source_sql = f"read_parquet('{source}', file_row_number = true)"
    times = ", ".join(f"epoch_ns({name}) AS {name}" for name in TIME_COLUMNS)
    con.execute(f"""
        CREATE TEMP TABLE keys AS
        SELECT file_row_number AS arrival, coalesce(session_id, '~row' || file_row_number) AS session, {times}
        FROM {source_sql} WHERE observed_time IS NOT NULL
    """)
    # Each session's distinct event times, with the time since its first event, pauses capped.
    con.execute(f"""
        CREATE TEMP TABLE events AS
        WITH times AS (SELECT DISTINCT session, observed_time AS event_time FROM keys),
        gaps AS (
            SELECT session, event_time,
                least(coalesce(event_time - lag(event_time) OVER w, 0), {MAX_GAP_NS}) AS gap
            FROM times WINDOW w AS (PARTITION BY session ORDER BY event_time)
        )
        SELECT session, event_time, (sum(gap) OVER (PARTITION BY session ORDER BY event_time))::BIGINT AS capped
        FROM gaps
    """)
    con.execute("""
        CREATE TEMP TABLE sessions AS
        SELECT session, min(event_time) AS first, max(capped) AS length,
            row_number() OVER (ORDER BY min(event_time), session) - 1 AS ordinal
        FROM events GROUP BY session
    """)
    count, mean_length = con.execute("SELECT count(*), avg(length) FROM sessions").fetchone()
    spacing = max(1, round(mean_length / LANE_SESSIONS))
    log(f"{count:,} sessions last {mean_length / 60e9:.1f} min on average; they start {spacing / 1e9:.1f} s apart")
    # A time's place in the lane: its session's start, plus the time since the session's first
    # event with pauses capped. A time before the first event keeps its distance.
    placed = []
    for name in TIME_COLUMNS:
        con.execute(f"""
            CREATE TEMP TABLE placed_{name} AS
            SELECT k.arrival, s.ordinal * {spacing}
                + CASE WHEN e.event_time IS NULL THEN k.{name} - s.first
                ELSE e.capped + least(k.{name} - e.event_time, {MAX_GAP_NS}) END
                AS {name}
            FROM keys k JOIN sessions s USING (session)
            ASOF LEFT JOIN events e ON k.session = e.session AND e.event_time <= k.{name}
        """)
        placed.append(f"JOIN placed_{name} p_{name} USING (arrival)")
    con.execute(f"""
        CREATE TEMP TABLE placed AS
        SELECT arrival, {", ".join(f"p_{name}.{name}" for name in TIME_COLUMNS)},
            s.ordinal * {spacing} AS {SESSION_START}
        FROM keys k JOIN sessions s USING (session) {" ".join(placed)}
    """)
    timestamps = ", ".join(f"make_timestamp_ns(p.{name}) AS {name}" for name in [*TIME_COLUMNS, SESSION_START])
    con.execute(f"""
        COPY (
            SELECT src.* EXCLUDE (file_row_number, {", ".join(TIME_COLUMNS)}, duration_ns), {timestamps},
                coalesce(p.end_time - p.start_time, src.duration_ns) AS duration_ns
            FROM {source_sql} src JOIN placed p ON src.file_row_number = p.arrival
            ORDER BY p.observed_time, p.arrival
        ) TO '{out}' (FORMAT parquet, ROW_GROUP_SIZE 50000, COMPRESSION zstd)
    """)
    log(f"wrote {pq.ParquetFile(out).metadata.num_rows:,} rows to {out}")


def load(project_id: str, source: Path, replay: Path, replace: bool) -> None:
    """Create the table from `replay`, with `source`'s columns and types plus the session start."""
    schema = pq.read_schema(source).append(pa.field(SESSION_START, pa.timestamp("ns")))
    spiral_client = client()
    project = spiral_client.project(project_id)
    head = project.branch(BRANCH)
    exists = REPLAY in set(root_names(spiral_client, project_id, head.commit_id))
    if exists and not replace:
        raise SystemExit(f"{project_id} already has {REPLAY}; pass --replace to rebuild it")
    parquet = pq.ParquetFile(replay)
    writer = project.table_writer(schema)
    rows = 0
    # Replay order is RowID order, which the replayer reads by.
    for group in range(parquet.num_row_groups):
        table = parquet.read_row_group(group).select(schema.names).cast(schema)
        for part in slices(table):
            append(writer, part)
        rows += table.num_rows
        log(f"  {rows:,} / {parquet.metadata.num_rows:,} rows")
    commit = project.branch(BRANCH).commit(f"Load {REPLAY}: {rows:,} rows")
    if exists:
        commit.drop_table(head.table(REPLAY))
    commit.create_table(REPLAY, writer.finish())
    log(f"loaded {REPLAY}: {rows:,} rows in commit {commit.publish().commit_id}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    for name, help in (("build", "sort the exported source into replay order"), ("load", "create the table")):
        command = commands.add_parser(name, help=help)
        command.add_argument("--source", type=Path, default=DATA / f"{SOURCE}.parquet")
        command.add_argument("--out", type=Path, default=DATA / f"{REPLAY}.parquet")
        if name == "load":
            add_project_arguments(command)
            command.add_argument("--replace", action="store_true", help=f"drop an existing {REPLAY} first")
    args = parser.parse_args()
    if args.command == "build":
        build(args.source, args.out)
    else:
        load(args.project, args.source, args.out, args.replace)


if __name__ == "__main__":
    main()
