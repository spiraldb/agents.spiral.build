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
the rows due by then form one batch, which the replayer ingests into three tables:

- `observations_live`: the rows;
- `session_activity_live`: one rollup per session in the batch;
- `replay_progress`: one row per batch, with the schedule and position a restart resumes from.

Ingesting stores a segment and makes no version. Each table's fold Automation (see
`create_tables.py`) appends what was ingested on its own schedule, so a batch shows up in the
tables at most a fold interval later, and not in all three at once.

A batch is finished once its progress row is stored, which is always after its other rows. A
restart folds every segment that earlier runs stored, resumes after the newest folded progress
row, and deletes the rows of any later batch from the other two tables, so no batch is half
there or there twice.
"""

from __future__ import annotations

import argparse
import fcntl
import json
import random
import re
import signal
import time
from collections import Counter
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from datetime import UTC, datetime
from pathlib import Path
from typing import TextIO

import numpy as np
import pyarrow as pa
import pyarrow.compute as pc
import spiral
from spiral import BranchMoved, PublishConflict, SortKey, Table, TopK
from spiral.expressions import column, gt, literal

from folds import drain
from schema import REPLAY_LINEAGE, REPLAY_PROGRESS, SESSION_ACTIVITY, TS
from settings import (
    ACTIVITY,
    BRANCH,
    LIVE,
    LIVE_TABLES,
    PROGRESS,
    SOURCE,
    WINDOWS,
    add_project_arguments,
    client,
    log,
)
from slices import slices

VIRTUAL_ROW = "_virtual_row"
SOURCE_ROW = "_source_row"
PROMPT_CHARS = 300
# Columns that identify a session's rows; each pass gives them new values.
ID_COLUMNS = ("id", "trace_id", "span_id", "parent_span_id", "session_id", "parent_session_id", "correlation_id")
TIME_COLUMNS = ("start_time", "end_time", "completion_start_time", "observed_time")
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

    It opens the source again for every chunk: a long-lived Table handle's reads fail once its
    storage grant expires (spiraldb/spiraldb#10575)."""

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

    def take_due(self, now_ns: int, max_rows: int) -> pa.Table | None:
        """The oldest buckets that have ended by `now_ns`, at least one and up to about
        `max_rows` rows, in arrival order; None when no bucket has ended."""
        parts: list[pa.Table] = []
        for key in sorted(k for k in self.buckets if (k + 1) * self.interval_ns <= now_ns):
            bucket = self.buckets[key]
            if parts and sum(p.num_rows for p in parts) + sum(p.num_rows for p, _ in bucket) > max_rows:
                break
            parts.extend(part for part, _ in self.buckets.pop(key))
            self.emitted_before = (key + 1) * self.interval_ns
        if not parts:
            return None
        rows = pa.concat_tables(parts)
        return rows.take(pc.sort_indices(rows, [("observed_time", "ascending"), (VIRTUAL_ROW, "ascending")]))

    @property
    def rows(self) -> int:
        return sum(part.num_rows for bucket in self.buckets.values() for part, _ in bucket)

    def first_virtual_row(self) -> int | None:
        return min((first for bucket in self.buckets.values() for _, first in bucket), default=None)


def _json(text: str | None) -> dict:
    try:
        value = json.loads(text) if text else {}
    except ValueError:
        return {}
    return value if isinstance(value, dict) else {}


def _content(text: str | None) -> str | None:
    content = _json(text).get("content")
    return content if isinstance(content, str) else None


# Context the harness injects ahead of the user's words. Mirrors `isBoilerplate` in the app's
# sessionTitle.ts.
INJECTED = re.compile(
    r"^\s*(<(recommended_plugins|environment_context|INSTRUCTIONS|user_instructions|system-reminder|local-command-[\w-]+)>"
    r"|# (AGENTS|CLAUDE)\.md|Caveat: The messages below)",
    re.IGNORECASE,
)
COMMAND = re.compile(r"<command-name>\s*(/?[^<\s]+)\s*</command-name>")
COMMAND_ARGS = re.compile(r"<command-args>([\s\S]*?)</command-args>")
UTILITY_COMMANDS = {
    "/model",
    "/clear",
    "/compact",
    "/config",
    "/cost",
    "/help",
    "/login",
    "/logout",
    "/status",
    "/resume",
    "/exit",
}


def is_boilerplate(prompt: str) -> bool:
    """Whether a prompt is harness context or a utility command rather than the user's ask."""
    if INJECTED.match(prompt):
        return True
    command = COMMAND.search(prompt)
    args = COMMAND_ARGS.search(prompt)
    return command is not None and not (args and args.group(1).strip()) and command.group(1) in UTILITY_COMMANDS


def _ai_title(output: str | None) -> str | None:
    title = _json(_content(output)).get("aiTitle")
    return title if isinstance(title, str) else None


def session_rollups(rows: pa.Table, batch_seq: int) -> pa.Table:
    columns = [
        "tenant_id",
        "project_id",
        "session_id",
        "replay_pass",
        "source_session_id",
        "trace_id",
        "parent_session_id",
        "service_name",
        "type",
        "name",
        "provided_model_name",
        "attributes",
    ]
    data = {name: rows[name].to_pylist() for name in columns}
    observed = rows["observed_time"].cast(pa.int64()).to_numpy()
    sessions: dict[str, dict] = {}
    models: dict[str, Counter] = {}
    harnesses: dict[str, Counter] = {}
    for i, session_id in enumerate(data["session_id"]):
        if session_id is None:
            continue
        s = sessions.get(session_id)
        if s is None:
            s = sessions[session_id] = {
                "tenant_id": data["tenant_id"][i],
                "project_id": data["project_id"][i],
                "session_id": session_id,
                "replay_pass": data["replay_pass"][i],
                "source_session_id": data["source_session_id"][i],
                "trace_id": data["trace_id"][i],
                "parent_session_id": data["parent_session_id"][i],
                "harness": None,
                "batch_seq": batch_seq,
                "first_observed_time": int(observed[i]),
                "events": 0,
                "tool_calls": 0,
                "llm_turns": 0,
                "user_prompts": 0,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_read_tokens": 0,
                "model": None,
                "repo_id": None,
                "ai_title": None,
                "first_prompt": None,
            }
            models[session_id] = Counter()
            harnesses[session_id] = Counter()
        s["last_observed_time"] = int(observed[i])
        s["events"] += 1
        name = data["name"][i]
        s["tool_calls"] += data["type"][i] == "TOOL"
        s["llm_turns"] += name == "assistant_response"
        # SWE-chat names the harness "unknown" on some rows of sessions whose other rows name it.
        if data["service_name"][i] and data["service_name"][i] != "unknown":
            harnesses[session_id][data["service_name"][i]] += 1
        if data["provided_model_name"][i]:
            models[session_id][data["provided_model_name"][i]] += 1
        attributes = _json(data["attributes"][i])
        s["input_tokens"] += int(attributes.get("input_tokens") or 0)
        s["output_tokens"] += int(attributes.get("output_tokens") or 0)
        s["cache_read_tokens"] += int(attributes.get("cache_read_input_tokens") or 0)
        s["repo_id"] = s["repo_id"] or attributes.get("repo_id")
        if name == "user_prompt":
            s["user_prompts"] += 1
            current = s["first_prompt"]
            if current is None or is_boilerplate(current):
                prompt = _content(rows["input"][i].as_py())
                if prompt and (current is None or not is_boilerplate(prompt)):
                    s["first_prompt"] = prompt[:PROMPT_CHARS]
        elif name == "ai_title":
            s["ai_title"] = _ai_title(rows["output"][i].as_py()) or s["ai_title"]
    for session_id, s in sessions.items():
        s["minute"] = s["first_observed_time"] // 60_000_000_000
        s["model"] = models[session_id].most_common(1)[0][0] if models[session_id] else None
        s["harness"] = harnesses[session_id].most_common(1)[0][0] if harnesses[session_id] else None
    return pa.Table.from_pylist(list(sessions.values()), schema=SESSION_ACTIVITY)


def ingest(table: Table, rows: pa.Table) -> list[spiral.IngestedSegment]:
    """Ingest `rows` as one segment per slice, retrying each slice with the same rows after an
    error: the handle's writer then stores it once."""
    segments = []
    for part in slices(rows):
        for attempt in range(INGEST_ATTEMPTS):
            try:
                segments.append(table.ingest(part))
                break
            except spiral.SpiralError as error:
                if attempt == INGEST_ATTEMPTS - 1:
                    raise
                log(f"ingest failed, retrying ({attempt + 1}/{INGEST_ATTEMPTS}): {str(error)[:200]}")
                time.sleep(min(10.0, 0.5 * 2 ** min(attempt, 5)) * (0.5 + random.random()))
    return segments


class Ingester:
    """Ingests each batch into the live tables, the progress row last.

    It keeps one handle per table for its whole run, so each table's segments come from one
    writer, numbered in order; the SDK moves to a new writer when one expires."""

    def __init__(self, project: spiral.Project) -> None:
        head = project.branch(BRANCH)
        self.tables = {name: head.table(name) for name in LIVE_TABLES}
        self.live_schema = self.tables[LIVE].schema()

    def ingest(self, batch: pa.Table, activity: pa.Table, progress: dict) -> spiral.IngestedSegment:
        """Store the batch; return the observations' last segment."""
        with ThreadPoolExecutor(2) as pool:
            # Segments must match the table's schema, including which columns are required.
            observations = pool.submit(ingest, self.tables[LIVE], batch.cast(self.live_schema))
            pool.submit(ingest, self.tables[ACTIVITY], activity).result()
            segments = observations.result()
        progress = {**progress, "ingested_at": time.time_ns()}
        ingest(self.tables[PROGRESS], pa.Table.from_pylist([progress], schema=REPLAY_PROGRESS))
        return segments[-1]


def last_progress(head: spiral.BranchHead) -> dict | None:
    """The newest folded `replay_progress` row, timestamps as epoch nanoseconds."""
    last = head.table(PROGRESS).scan(top_k=TopK(1, [SortKey("batch_seq", descending=True)])).to_table()
    if not last.num_rows:
        return None
    return {
        name: (values.cast(pa.int64()) if pa.types.is_timestamp(values.type) else values)[0].as_py()
        for name, values in zip(last.column_names, last.columns, strict=True)
    }


def discard_unfinished(project: spiral.Project, finished: int) -> None:
    """Delete the rows of batches after `finished`, whose progress row was never stored."""
    unfinished = gt(column("batch_seq"), literal(finished, pa.int64()))
    for name in (LIVE, ACTIVITY):
        for attempt in range(10):
            head = project.branch(BRANCH)
            deleted = head.table(name).delete_rows(unfinished)
            if not deleted.rows:
                break
            commit = head.commit(f"Discard {deleted.rows} rows of unfinished replay batches from {name}")
            commit.update_table(deleted.table)
            try:
                log(
                    f"discarded {deleted.rows:,} rows of batches after {finished} from {name} in commit "
                    f"{commit.publish().commit_id}"
                )
                break
            except (BranchMoved, PublishConflict):
                log(f"branch moved while discarding from {name}; retrying ({attempt + 1})")
        else:
            raise SystemExit(f"could not discard the unfinished batches from {name}")


def recover(spiral_client: spiral.Client, project_id: str) -> dict | None:
    """Fold everything earlier runs ingested, discard what their last batch left half stored, and
    return the newest progress row, or None when no batch finished."""
    log("folding what earlier runs ingested")
    with ThreadPoolExecutor(len(LIVE_TABLES)) as pool:
        for future in [pool.submit(drain, spiral_client, project_id, name) for name in LIVE_TABLES]:
            future.result()
    project = spiral_client.project(project_id)
    state = last_progress(project.branch(BRANCH))
    discard_unfinished(project, -1 if state is None else state["batch_seq"])
    return state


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

    state = recover(spiral_client, args.project)
    if state is None:
        # The first sessions started `--backfill` ago, so the live tables open with history.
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
        stopped_for = time.time_ns() - state["ingested_at"]
        schedule = schedule_for(
            state["sessions_per_minute"], state["realtime_ns"], state["schedule_wall_anchor"] + stopped_for
        )
        reader = SourceReader(open_source, timed_rows, schedule, state["resume_virtual_row"])
        pending = Pending(interval_ns, emitted_before=state["emitted_before"] + stopped_for)
        log(f"resuming at batch {batch_seq} in pass {reader.replay_pass} after {stopped_for / 1e9:,.0f} s stopped")

    stopping = False

    def stop(*_: object) -> None:
        nonlocal stopping
        stopping = True
        log("stopping after the current batch")

    signal.signal(signal.SIGINT, stop)
    signal.signal(signal.SIGTERM, stop)

    ingester = Ingester(spiral_client.project(args.project))
    batches = 0
    while not stopping:
        tick = time.time()
        now_ns = time.time_ns()
        # Every row due by `now_ns` is read first: an unread row arrives after `now_ns`.
        for replay_pass, first_row, rows in reader.take_until(schedule.position_at(now_ns)):
            pending.add(replay_rows(rows, replay_pass, first_row, starts, schedule))
        while not stopping and (batch := pending.take_due(now_ns - DUE_MARGIN_NS, args.max_batch_rows)) is not None:
            n = batch.num_rows
            batch = batch.drop_columns([VIRTUAL_ROW]).append_column(
                "batch_seq", pa.array(np.full(n, batch_seq, np.int64))
            )
            activity = session_rollups(batch, batch_seq)
            pending_row = pending.first_virtual_row()
            resume_row = reader.next_virtual_row if pending_row is None else min(pending_row, reader.next_virtual_row)
            progress = {
                "batch_seq": batch_seq,
                "rows": n,
                "sessions": activity.num_rows,
                "replay_pass": reader.replay_pass,
                "source_time": reader.read_through,
                "sessions_per_minute": 60e9 / schedule.ns_per_session,
                "realtime_ns": schedule.realtime_ns,
                "schedule_wall_anchor": schedule.wall_anchor,
                "emitted_before": pending.emitted_before,
                "resume_virtual_row": resume_row,
            }
            started = time.time()
            segment = ingester.ingest(batch, activity, progress)
            log(
                f"batch {batch_seq}: {n:,} rows, {activity.num_rows} sessions, pass {reader.replay_pass} read to "
                f"{utc(reader.read_through)}, {pending.rows:,} pending, ingested in {time.time() - started:.2f}s "
                f"(segment {segment.sequence} of writer {segment.writer[:13]})"
            )
            batch_seq, batches = batch_seq + 1, batches + 1
            if args.batches and batches >= args.batches:
                stopping = True
        time.sleep(max(0.0, args.interval - (time.time() - tick)))
    log("replay stopped")


if __name__ == "__main__":
    main()
