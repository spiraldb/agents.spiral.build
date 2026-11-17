"""Replay SWE-chat as a live, never-ending stream of coding-agent traces.

The replay reads the timed rows of `observations_by_arrival` in order, pass after pass, and only
ever adds rows. Each pass replays every source session again as a new session: its IDs get a
`~r<pass>` suffix, and the `replay_pass` and `source_session_id` columns name the pass and the
original session. `observations_live` therefore holds each conversation once per pass.

Every timestamp is moved to the moment the replay emits the row:

- sessions start at a steady `--sessions-per-minute`, in their original order;
- each session plays at its original pace for its first `--realtime`. After that it keeps up
  with the replay, so a session that was left open for days finishes minutes later instead.

`observed_time` is when the row arrives. Rows without any time are skipped. Every `--interval`,
the rows due by then form one batch, which the replayer ingests into `observations_live` as one
segment. Ingesting makes no version; the table's fold Automation (see `create_tables.py`)
appends what was ingested, so a batch shows up at most a fold interval later, whole.

Because a batch is one segment, it is in the table entirely or not at all. The schedule and
position a restart resumes from are kept in `data/replayer-<project>.json`, written before each
batch is ingested together with the state before it. A restart folds what earlier runs ingested
and resumes from the state of the newest batch in the table, so no batch is skipped or there twice.
"""

from __future__ import annotations

import argparse
import fcntl
import json
import os
import random
import signal
import time
from collections.abc import Callable
from datetime import UTC, datetime
from pathlib import Path
from typing import TextIO

import numpy as np
import pyarrow as pa
import pyarrow.compute as pc
import spiral
from spiral import SortKey, Table, TopK

from folds import drain
from schema import REPLAY_LINEAGE, TS
from settings import BRANCH, LIVE, SOURCE, WINDOWS, add_project_arguments, client, log
from slices import MAX_BYTES

VIRTUAL_ROW = "_virtual_row"
SOURCE_ROW = "_source_row"
# Columns that identify a session's rows; each pass gives them new values.
ID_COLUMNS = ("id", "trace_id", "span_id", "parent_span_id", "session_id", "parent_session_id", "correlation_id")
TIME_COLUMNS = ("start_time", "end_time", "completion_start_time", "observed_time")
# Token counts SWE-chat keeps in `attributes`, copied into the typed columns that readers sum.
TOKEN_COLUMNS = ("input_tokens", "output_tokens")
# How much faster than originally a session runs after its realtime window, at most; the reader
# can be far faster where the source is quiet. Restarts assume the same value.
CATCH_UP_SPEED = 120
# Rounding can place a row that is not read yet up to a few nanoseconds before its reach time.
DUE_MARGIN_NS = 1_000_000
INGEST_ATTEMPTS = 30
DATA = Path(__file__).resolve().parent.parent / "data"


class Schedule:
    """When the replay emits each source row.

    Sessions start one after another, `ns_per_session` apart, in their original order, and each
    pass starts them all again after the one before. A position counts the sessions started
    since the first pass began. The reader reaches a row's original time at the position
    interpolated between the session starts around it, so quiet and busy stretches of the source
    both start sessions at the same rate.

    A session plays at its original pace for its first `realtime_ns`. Its later rows follow the
    reader, as far behind it as that window left them, but at most `CATCH_UP_SPEED` times their
    original pace. Each placement depends only on the row and its pass, so a restart recomputes
    exactly which rows it already emitted.
    """

    def __init__(
        self, session_starts: np.ndarray, last_ns: int, ns_per_session: float, realtime_ns: int, wall_anchor: int
    ) -> None:
        starts, counts = np.unique(session_starts, return_counts=True)
        self.base = int(starts[0])
        # Knots: each distinct start with the number of sessions before it, then the pass's end.
        self.knot_times = np.append(starts - self.base, last_ns + 1 - self.base).astype(np.float64)
        self.knot_positions = np.append(np.cumsum(counts) - counts, counts.sum()).astype(np.float64)
        self.sessions = int(counts.sum())
        self.ns_per_session, self.realtime_ns, self.wall_anchor = ns_per_session, realtime_ns, wall_anchor

    def position(self, original: np.ndarray, replay_pass: int) -> np.ndarray:
        offset = (original - self.base).astype(np.float64)
        return (replay_pass - 1) * self.sessions + np.interp(offset, self.knot_times, self.knot_positions)

    def position_at(self, wall_ns: int) -> float:
        return (wall_ns - self.wall_anchor) / self.ns_per_session

    def wall_of(self, position: np.ndarray) -> np.ndarray:
        return self.wall_anchor + (position * self.ns_per_session).astype(np.int64)

    def place(self, original: np.ndarray, session_start: np.ndarray, replay_pass: int) -> np.ndarray:
        """Wall times of `original` times in sessions that started at `session_start`."""
        since = original - session_start
        started = self.wall_of(self.position(session_start, replay_pass))
        reached = self.wall_of(self.position(original, replay_pass))
        window_end = self.wall_of(self.position(session_start + self.realtime_ns, replay_pass))
        behind = np.maximum(started + self.realtime_ns - window_end, 0)
        catching_up = started + self.realtime_ns + ((since - self.realtime_ns) / CATCH_UP_SPEED).astype(np.int64)
        placed = np.where(since <= self.realtime_ns, started + since, np.maximum(reached + behind, catching_up))
        # Never before the reader reaches the row, so every row due by a time has been read by then.
        return np.maximum(placed, reached)


def source_time(source: Table, row: int) -> int | None:
    value = source.scan(columns=["observed_time"], row_ids=[(row, row + 1)]).to_table()["observed_time"][0]
    return value.cast(pa.int64()).as_py() if value.is_valid else None


def first_row_at(source: Table, total: int, at_ns: int) -> int:
    """The first source row whose original time is at or after `at_ns`; untimed rows sort last."""
    lo, hi = 0, total
    while lo < hi:
        mid = (lo + hi) // 2
        t = source_time(source, mid)
        if t is not None and t < at_ns:
            lo = mid + 1
        else:
            hi = mid
    return lo


def session_starts(head: spiral.BranchHead) -> dict[str, int]:
    """Each timed source session's first original time."""
    windows = head.table(WINDOWS).scan(columns=["session_id", "first_observed_time"]).to_table()
    firsts = windows["first_observed_time"].cast(pa.int64()).to_pylist()
    return {
        s: t for s, t in zip(windows["session_id"].to_pylist(), firsts, strict=True) if s is not None and t is not None
    }


class SourceReader:
    """Reads the source's timed rows in order, pass after pass. Virtual row
    `(pass - 1) * rows + row` is source row `row` in pass `pass`.

    It opens the source again for every chunk: in SDKs without spiraldb/spiraldb#10575, a
    long-lived Table handle's reads fail once its storage grant expires."""

    def __init__(
        self, open_source: Callable[[], Table], rows: int, schedule: Schedule, start: int, chunk: int = 50_000
    ) -> None:
        self.open_source, self.rows, self.schedule, self.chunk = open_source, rows, schedule, chunk
        self.buffer = pa.table({})
        self.buffer_start = start
        self.originals = np.empty(0, dtype=np.int64)  # original observed times of the buffer's rows
        self.positions = np.empty(0, dtype=np.float64)  # where the schedule reaches each of them
        self.pos = 0
        self.read_through: int | None = None  # original time of the last row taken

    @property
    def next_virtual_row(self) -> int:
        return self.buffer_start + self.pos

    @property
    def replay_pass(self) -> int:
        return self.next_virtual_row // self.rows + 1

    def _refill(self) -> None:
        start = self.next_virtual_row
        passes, row = divmod(start, self.rows)
        end = min(self.rows, row + self.chunk)
        rows = self.open_source().scan(row_ids=[(row, end)], row_id_column=SOURCE_ROW).to_table()
        rows = rows.sort_by([(SOURCE_ROW, "ascending")]).drop_columns([SOURCE_ROW])
        self.buffer, self.buffer_start, self.pos = rows, start, 0
        self.originals = rows["observed_time"].cast(pa.int64()).to_numpy()
        self.positions = self.schedule.position(self.originals, passes + 1)

    def take_until(self, position: float) -> list[tuple[int, int, pa.Table]]:
        """`(pass, first virtual row, rows)` for the rows the schedule reaches by `position`."""
        taken = []
        while True:
            if self.pos >= self.buffer.num_rows:
                self._refill()
            count = int(np.searchsorted(self.positions[self.pos :], position, side="right"))
            if count == 0:
                return taken
            first = self.next_virtual_row
            taken.append((first // self.rows + 1, first, self.buffer.slice(self.pos, count)))
            self.pos += count
            self.read_through = int(self.originals[self.pos - 1])
            if self.pos < self.buffer.num_rows:
                return taken


def replay_rows(
    rows: pa.Table, replay_pass: int, first_virtual_row: int, starts: dict[str, int], schedule: Schedule
) -> pa.Table:
    """Source rows as this pass replays them: new IDs, lineage columns, and timestamps on the
    replay schedule, plus the `_virtual_row` that orders them and resumes the replay."""
    observed = rows["observed_time"].cast(pa.int64()).to_numpy()
    sessions = rows["session_id"].to_pylist()
    # A row of a session without a window starts its own; no session starts after its rows.
    session_start = np.minimum(
        np.array([starts.get(s, t) for s, t in zip(sessions, observed, strict=True)], np.int64), observed
    )
    placed = {}
    for name in TIME_COLUMNS:
        values = rows[name].combine_chunks()
        valid = values.is_valid().to_numpy(zero_copy_only=False)
        original = values.cast(pa.int64()).fill_null(0).to_numpy(zero_copy_only=False)
        placed[name] = pa.array(schedule.place(original, session_start, replay_pass), TS, mask=~valid)
    timed = pc.and_(placed["start_time"].is_valid(), placed["end_time"].is_valid())
    measured = pc.subtract(placed["end_time"].cast(pa.int64()), placed["start_time"].cast(pa.int64()))
    placed["duration_ns"] = pc.if_else(timed, measured, rows["duration_ns"].combine_chunks())
    source_session = rows["session_id"]
    suffix = pa.scalar(f"~r{replay_pass}")
    for name in ID_COLUMNS:
        placed[name] = pc.binary_join_element_wise(rows[name], suffix, "")
    for name, values in placed.items():
        index = rows.schema.get_field_index(name)
        rows = rows.set_column(index, rows.schema.field(index), values)
    lineage = {
        "replay_pass": pa.array(np.full(rows.num_rows, replay_pass, np.int64)),
        "source_session_id": source_session,
    }
    for field in REPLAY_LINEAGE:
        rows = rows.append_column(field, lineage[field.name])
    virtual_rows = np.arange(first_virtual_row, first_virtual_row + rows.num_rows, dtype=np.int64)
    return rows.append_column(VIRTUAL_ROW, pa.array(virtual_rows))


def with_typed_tokens(rows: pa.Table) -> pa.Table:
    """`rows` with each token column filled, where it is null, from the count in `attributes`."""
    attributes = [_json(text) for text in rows["attributes"].to_pylist()]
    for name in TOKEN_COLUMNS:
        counts = pa.array([_count(a.get(name)) for a in attributes], pa.int64())
        index = rows.schema.get_field_index(name)
        rows = rows.set_column(index, rows.schema.field(index), pc.coalesce(rows[name], counts))
    return rows


def _json(text: str | None) -> dict:
    try:
        value = json.loads(text) if text else {}
    except ValueError:
        return {}
    return value if isinstance(value, dict) else {}


def _count(value: object) -> int | None:
    try:
        return int(value) if value is not None else None
    except (TypeError, ValueError):
        return None


class Pending:
    """Rows read but not yet emitted, bucketed by the `interval_ns` of wall time they arrive in.
    A bucket is emitted whole once it has ended, so `emitted_before` is a single wall time: every
    row that arrives before it has been emitted, and no row after it has."""

    def __init__(self, interval_ns: int, emitted_before: int) -> None:
        self.interval_ns = interval_ns
        self.emitted_before = emitted_before
        self.buckets: dict[int, list[tuple[pa.Table, int]]] = {}

    def add(self, rows: pa.Table) -> None:
        arrival = rows["observed_time"].cast(pa.int64()).to_numpy()
        keep = arrival >= self.emitted_before  # rows that arrive earlier were emitted before a restart
        order = np.flatnonzero(keep)[np.argsort(arrival[keep], kind="stable")]
        if not len(order):
            return
        rows, keys = rows.take(order), arrival[order] // self.interval_ns
        bounds = [0, *(np.flatnonzero(np.diff(keys)) + 1).tolist(), len(keys)]
        for start, end in zip(bounds, bounds[1:], strict=False):
            part = rows.slice(start, end - start)
            self.buckets.setdefault(int(keys[start]), []).append((part, pc.min(part[VIRTUAL_ROW]).as_py()))

    def take_due(self, now_ns: int, max_rows: int, max_bytes: int) -> pa.Table | None:
        """The oldest buckets that have ended by `now_ns`, at least one and up to `max_rows` rows
        and `max_bytes`, in arrival order; None when no bucket has ended."""
        parts: list[pa.Table] = []
        rows = size = 0
        for key in sorted(k for k in self.buckets if (k + 1) * self.interval_ns <= now_ns):
            bucket = [part for part, _ in self.buckets[key]]
            bucket_rows, bucket_size = sum(p.num_rows for p in bucket), sum(p.nbytes for p in bucket)
            if parts and (rows + bucket_rows > max_rows or size + bucket_size > max_bytes):
                break
            parts.extend(bucket)
            rows, size = rows + bucket_rows, size + bucket_size
            del self.buckets[key]
            self.emitted_before = (key + 1) * self.interval_ns
        if not parts:
            return None
        batch = pa.concat_tables(parts)
        return batch.take(pc.sort_indices(batch, [("observed_time", "ascending"), (VIRTUAL_ROW, "ascending")]))

    @property
    def rows(self) -> int:
        return sum(part.num_rows for bucket in self.buckets.values() for part, _ in bucket)

    def first_virtual_row(self) -> int | None:
        return min((first for bucket in self.buckets.values() for _, first in bucket), default=None)


class ResumeStates:
    """The replay's state after each of the last two batches, in a local file.

    The state after a batch is written before the batch is ingested, beside the state before it,
    so whichever of the two batches the table holds last, its state is here. A state holds the
    schedule (`sessions_per_minute`, `realtime_ns`, `schedule_wall_anchor`), the end of the
    emitted rows (`emitted_before`), where reading resumes (`resume_virtual_row`) and when the
    batch was taken (`taken_at`), which a restart shifts the schedule by.
    """

    def __init__(self, project_id: str) -> None:
        self.path = DATA / f"replayer-{project_id}.json"

    def load(self) -> list[dict]:
        try:
            return json.loads(self.path.read_text())["states"]
        except FileNotFoundError:
            return []

    def save(self, previous: dict | None, state: dict) -> None:
        states = [s for s in (previous, state) if s is not None]
        temporary = self.path.with_suffix(".tmp")
        with temporary.open("w") as handle:
            json.dump({"states": states}, handle)
            handle.flush()
            os.fsync(handle.fileno())
        temporary.replace(self.path)

    def clear(self) -> None:
        self.path.unlink(missing_ok=True)


def ingest(table: Table, rows: pa.Table) -> spiral.IngestedSegment:
    """Ingest `rows` as one segment, retrying with the same rows after an error: the handle's
    writer then stores them once."""
    for attempt in range(INGEST_ATTEMPTS):
        try:
            return table.ingest(rows)
        except spiral.SpiralError as error:
            if attempt == INGEST_ATTEMPTS - 1:
                raise
            log(f"ingest failed, retrying ({attempt + 1}/{INGEST_ATTEMPTS}): {str(error)[:200]}")
            time.sleep(min(10.0, 0.5 * 2 ** min(attempt, 5)) * (0.5 + random.random()))
    raise AssertionError("unreachable")


def newest_batch(head: spiral.BranchHead) -> int | None:
    """The newest `batch_seq` in the folded table, or None when it holds no rows."""
    top = head.table(LIVE).scan(columns=["batch_seq"], top_k=TopK(1, [SortKey("batch_seq", descending=True)]))
    batches = top.to_table()["batch_seq"]
    return batches[0].as_py() if len(batches) else None


def recover(spiral_client: spiral.Client, project_id: str, states: ResumeStates) -> dict | None:
    """Fold everything earlier runs ingested and return the state after the newest batch in the
    table, or None when it holds none."""
    log(f"folding what earlier runs ingested into {LIVE}")
    drain(spiral_client, project_id, LIVE)
    newest = newest_batch(spiral_client.project(project_id).branch(BRANCH))
    if newest is None:
        return None
    for state in states.load():
        if state["batch_seq"] == newest:
            return state
    raise SystemExit(
        f"{LIVE} ends at batch {newest}, but {states.path} has no state for it; "
        "run create_tables.py --reset to start the replay again"
    )


def hold_single_writer_lock(project_id: str) -> TextIO:
    """Exit unless this is the only replayer of `project_id` on this machine."""
    DATA.mkdir(exist_ok=True)
    lock = DATA / f"replayer-{project_id}.lock"
    handle = lock.open("w")
    try:
        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        raise SystemExit(f"another replayer holds {lock}; stop it first") from None
    return handle


def parse_duration(text: str) -> int:
    units = {"s": 1, "m": 60, "h": 3600, "d": 86400}
    return int(float(text[:-1]) * units[text[-1]] * 1_000_000_000)


def utc(at: int | None) -> str:
    return "nothing" if at is None else f"{datetime.fromtimestamp(at / 1e9, UTC):%Y-%m-%d %H:%M}"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    add_project_arguments(parser, source=True)
    parser.add_argument("--sessions-per-minute", type=float, default=5.0, help="how often sessions start (fresh start)")
    parser.add_argument("--realtime", default="30m", help="how long each session keeps its original pace (fresh start)")
    parser.add_argument("--interval", type=float, default=10.0, help="seconds between batches")
    parser.add_argument(
        "--backfill", default="15m", help="wall time of history a fresh start writes at once, e.g. 15m, 1h"
    )
    parser.add_argument("--max-batch-rows", type=int, default=20_000)
    parser.add_argument("--batches", type=int, help="stop after this many batches")
    args = parser.parse_args()

    lock = hold_single_writer_lock(args.project)  # noqa: F841 - held for the life of the process
    states = ResumeStates(args.project)
    spiral_client = client()
    source_project = args.source_project or args.project
    source_head = spiral_client.project(source_project).branch(BRANCH)
    source = source_head.table(SOURCE)
    total = sum(s.estimated_rows or (s.end - s.start) for s in source.scan(columns=["observed_time"]).splits())
    timed_rows = first_row_at(source, total, np.iinfo(np.int64).max)
    starts = session_starts(source_head)
    last_ns = source_time(source, timed_rows - 1)
    interval_ns = int(args.interval * 1e9)

    def schedule_for(sessions_per_minute: float, realtime_ns: int, wall_anchor: int) -> Schedule:
        return Schedule(
            np.fromiter(starts.values(), np.int64), last_ns, 60e9 / sessions_per_minute, realtime_ns, wall_anchor
        )

    def open_source() -> Table:
        return spiral_client.project(source_project).branch(BRANCH).table(SOURCE)

    state = recover(spiral_client, args.project, states)
    if state is None:
        # The first sessions started `--backfill` ago, so the live table opens with history.
        schedule = schedule_for(
            args.sessions_per_minute, parse_duration(args.realtime), time.time_ns() - parse_duration(args.backfill)
        )
        batch_seq = 0
        reader = SourceReader(open_source, timed_rows, schedule, 0)
        pending = Pending(interval_ns, emitted_before=0)
        log(
            f"fresh start: {schedule.sessions:,} sessions and {timed_rows:,} rows per pass, {args.backfill} of backfill"
        )
    else:
        batch_seq = state["batch_seq"] + 1
        # Shift the schedule by the time the replay was stopped, so it resumes where it was.
        stopped_for = time.time_ns() - state["taken_at"]
        schedule = schedule_for(
            state["sessions_per_minute"], state["realtime_ns"], state["schedule_wall_anchor"] + stopped_for
        )
        reader = SourceReader(open_source, timed_rows, schedule, state["resume_virtual_row"])
        pending = Pending(interval_ns, emitted_before=state["emitted_before"] + stopped_for)
        log(f"resuming at batch {batch_seq} in pass {reader.replay_pass} after {stopped_for / 1e9:,.0f} s stopped")
        # `state` stays the state before the next batch: a later restart that shifts it by its own
        # `taken_at` lands on this run's shifted schedule.

    stopping = False

    def stop(*_: object) -> None:
        nonlocal stopping
        stopping = True
        log("stopping after the current batch")

    signal.signal(signal.SIGINT, stop)
    signal.signal(signal.SIGTERM, stop)

    # One handle for the whole run, so its segments come from one writer, numbered in order; the
    # SDK moves to a new writer when one stops taking segments.
    table = spiral_client.project(args.project).branch(BRANCH).table(LIVE)
    live_schema = table.schema()
    batches = 0
    while not stopping:
        tick = time.time()
        now_ns = time.time_ns()
        # Every row due by `now_ns` is read first: an unread row arrives after `now_ns`.
        for replay_pass, first_row, rows in reader.take_until(schedule.position_at(now_ns)):
            pending.add(replay_rows(rows, replay_pass, first_row, starts, schedule))
        while (
            not stopping
            and (batch := pending.take_due(now_ns - DUE_MARGIN_NS, args.max_batch_rows, MAX_BYTES)) is not None
        ):
            n = batch.num_rows
            batch_seq_column = pa.array(np.full(n, batch_seq, np.int64))
            batch = with_typed_tokens(batch.drop_columns([VIRTUAL_ROW]).append_column("batch_seq", batch_seq_column))
            pending_row = pending.first_virtual_row()
            resume_row = reader.next_virtual_row if pending_row is None else min(pending_row, reader.next_virtual_row)
            taken = {
                "batch_seq": batch_seq,
                "taken_at": time.time_ns(),
                "sessions_per_minute": 60e9 / schedule.ns_per_session,
                "realtime_ns": schedule.realtime_ns,
                "schedule_wall_anchor": schedule.wall_anchor,
                "emitted_before": pending.emitted_before,
                "resume_virtual_row": resume_row,
            }
            states.save(state, taken)
            started = time.time()
            # Segments must match the table's schema, including which columns are required.
            segment = ingest(table, batch.cast(live_schema))
            log(
                f"batch {batch_seq}: {n:,} rows, pass {reader.replay_pass} read to {utc(reader.read_through)}, "
                f"{pending.rows:,} pending, ingested in {time.time() - started:.2f}s "
                f"(segment {segment.sequence} of writer {segment.writer[:13]})"
            )
            state, batch_seq, batches = taken, batch_seq + 1, batches + 1
            if args.batches and batches >= args.batches:
                stopping = True
        time.sleep(max(0.0, args.interval - (time.time() - tick)))
    log("replay stopped")


if __name__ == "__main__":
    main()
