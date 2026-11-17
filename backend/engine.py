"""The replay: SWE-chat as a live, never-ending stream of coding-agent traces.

The replay reads the timed rows of `observations_by_arrival` in order, pass after pass, and only
ever adds rows. Each pass replays every source session again as a new session: its IDs get a
`~r<pass>` suffix, and the `replay_pass` and `source_session_id` columns name the pass and the
original session. `observations_live` therefore holds each conversation once per pass.

Every timestamp is moved to the moment the replay emits the row: sessions start at a steady rate,
in their original order, and each plays at its original pace for its first minutes, then keeps up
with the replay. `observed_time` is when the row arrives. Every interval, the rows due by then
form one batch, which `role.py` ingests into `observations_live` as one segment.

A batch's state (the schedule, the end of the emitted rows and where reading resumes) is what a
restart resumes from. The schedule is piecewise: a change of rate or pace starts a new segment at
the position the replay has reached, so every row it placed before keeps its time, and a restart
recomputes exactly which rows it already emitted.
"""

from __future__ import annotations

import json
import random
import time
from dataclasses import asdict, dataclass
from datetime import UTC, datetime

import numpy as np
import pyarrow as pa
import pyarrow.compute as pc
import spiral
from spiral import SortKey, Table, TopK

from schema import EXTRACTED_COLUMNS, REPLAY_LINEAGE, TS
from settings import BRANCH, LIVE, SOURCE, WINDOWS, log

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


@dataclass(frozen=True)
class Segment:
    """From `position` on, sessions start `ns_per_session` apart and each plays at its original
    pace for its first `realtime_ns`; the replay reaches `position` at wall time `wall`."""

    position: float
    wall: int
    ns_per_session: float
    realtime_ns: int


class Schedule:
    """When the replay emits each source row.

    Sessions start one after another in their original order, and each pass starts them all again
    after the one before. A position counts the sessions started since the first pass began. The
    reader reaches a row's original time at the position interpolated between the session starts
    around it, so quiet and busy stretches of the source both start sessions at the same rate.

    A session plays at its original pace for its first `realtime_ns`. Its later rows follow the
    reader, as far behind it as that window left them, but at most `CATCH_UP_SPEED` times their
    original pace. Each placement depends only on the row, its pass and the segments, so a restart
    recomputes exactly which rows it already emitted.
    """

    def __init__(self, session_starts: np.ndarray, last_ns: int, segments: list[Segment]) -> None:
        starts, counts = np.unique(session_starts, return_counts=True)
        self.base = int(starts[0])
        # Knots: each distinct start with the number of sessions before it, then the pass's end.
        self.knot_times = np.append(starts - self.base, last_ns + 1 - self.base).astype(np.float64)
        self.knot_positions = np.append(np.cumsum(counts) - counts, counts.sum()).astype(np.float64)
        self.sessions = int(counts.sum())
        self.session_starts, self.last_ns = session_starts, last_ns
        self.segments = segments
        self._positions = np.array([s.position for s in segments], np.float64)
        self._walls = np.array([s.wall for s in segments], np.int64)
        self._ns = np.array([s.ns_per_session for s in segments], np.float64)
        self._realtime = np.array([s.realtime_ns for s in segments], np.int64)

    def with_segments(self, segments: list[Segment]) -> Schedule:
        return Schedule(self.session_starts, self.last_ns, segments)

    def shifted(self, delta_ns: int) -> Schedule:
        """This schedule `delta_ns` later, as after a stop of that long."""
        return self.with_segments(
            [Segment(s.position, s.wall + delta_ns, s.ns_per_session, s.realtime_ns) for s in self.segments]
        )

    def changed(self, at_ns: int, ns_per_session: float, realtime_ns: int) -> Schedule:
        """This schedule with a new rate and pace for sessions that start after `at_ns`."""
        last = self.segments[-1]
        if (last.ns_per_session, last.realtime_ns) == (ns_per_session, realtime_ns):
            return self
        at_ns = max(at_ns, last.wall)
        return self.with_segments(
            [*self.segments, Segment(self.position_at(at_ns), at_ns, ns_per_session, realtime_ns)]
        )

    def position(self, original: np.ndarray, replay_pass: int) -> np.ndarray:
        offset = (original - self.base).astype(np.float64)
        return (replay_pass - 1) * self.sessions + np.interp(offset, self.knot_times, self.knot_positions)

    def _segment(self, position: np.ndarray) -> np.ndarray:
        return np.maximum(np.searchsorted(self._positions, position, side="right") - 1, 0)

    def position_at(self, wall_ns: int) -> float:
        index = max(0, int(np.searchsorted(self._walls, wall_ns, side="right")) - 1)
        return float(self._positions[index] + (wall_ns - self._walls[index]) / self._ns[index])

    def wall_of(self, position: np.ndarray) -> np.ndarray:
        index = self._segment(position)
        return self._walls[index] + ((position - self._positions[index]) * self._ns[index]).astype(np.int64)

    def place(self, original: np.ndarray, session_start: np.ndarray, replay_pass: int) -> np.ndarray:
        """Wall times of `original` times in sessions that started at `session_start`."""
        start_position = self.position(session_start, replay_pass)
        realtime = self._realtime[self._segment(start_position)]
        since = original - session_start
        started = self.wall_of(start_position)
        reached = self.wall_of(self.position(original, replay_pass))
        window_end = self.wall_of(self.position(session_start + realtime, replay_pass))
        behind = np.maximum(started + realtime - window_end, 0)
        catching_up = started + realtime + ((since - realtime) / CATCH_UP_SPEED).astype(np.int64)
        placed = np.where(since <= realtime, started + since, np.maximum(reached + behind, catching_up))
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
    `(pass - 1) * rows + row` is source row `row` in pass `pass`."""

    def __init__(self, source: Table, rows: int, schedule: Schedule, start: int, chunk: int = 50_000) -> None:
        self.source, self.rows, self.schedule, self.chunk = source, rows, schedule, chunk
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
        rows = self.source.scan(row_ids=[(row, end)], row_id_column=SOURCE_ROW).to_table()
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


def live_rows(rows: pa.Table, batch_seq: int) -> pa.Table:
    """A batch's rows as `observations_live` stores them.

    Readers sum, filter and list values that SWE-chat keeps in JSON text, so they are copied into
    plain columns here: token counts into the typed columns where those are null, and the repo,
    the user's prompt and the AI title into `EXTRACTED_COLUMNS`. The JSON columns stay as they are.
    """
    rows = rows.drop_columns([VIRTUAL_ROW]).append_column(
        "batch_seq", pa.array(np.full(rows.num_rows, batch_seq, np.int64))
    )
    attributes = [_json(text) for text in rows["attributes"].to_pylist()]
    for name in TOKEN_COLUMNS:
        counts = pa.array([_count(a.get(name)) for a in attributes], pa.int64())
        index = rows.schema.get_field_index(name)
        rows = rows.set_column(index, rows.schema.field(index), pc.coalesce(rows[name], counts))
    names = rows["name"].to_pylist()
    inputs, outputs = rows["input"].to_pylist(), rows["output"].to_pylist()
    extracted = {
        "repo_id": [_text(a.get("repo_id")) for a in attributes],
        "prompt_text": [_content(i) if n == "user_prompt" else None for n, i in zip(names, inputs, strict=True)],
        "ai_title": [
            _text(_json(_content(o)).get("aiTitle")) if n == "ai_title" else None
            for n, o in zip(names, outputs, strict=True)
        ],
    }
    for field in EXTRACTED_COLUMNS:
        rows = rows.append_column(field, pa.array(extracted[field.name], field.type))
    return rows


def _json(text: str | None) -> dict:
    try:
        value = json.loads(text) if text else {}
    except ValueError:
        return {}
    return value if isinstance(value, dict) else {}


def _text(value: object) -> str | None:
    return value if isinstance(value, str) and value else None


def _content(text: str | None) -> str | None:
    """The `content` string of a JSON payload."""
    return _text(_json(text).get("content"))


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


class Replay:
    """The replay of the source into `observations_live`: which rows each batch holds.

    `start` sets it up from a batch's state, or fresh; `take` returns the next due batch, as the
    live table's rows, with the state after it.
    """

    def __init__(self, client: spiral.Client, source_project: str, interval_ns: int, backfill_ns: int) -> None:
        head = client.project(source_project).branch(BRANCH)
        self.source = head.table(SOURCE)
        total = sum(s.estimated_rows or (s.end - s.start) for s in self.source.scan(columns=["observed_time"]).splits())
        self.timed_rows = first_row_at(self.source, total, np.iinfo(np.int64).max)
        self.starts = session_starts(head)
        self.last_ns = source_time(self.source, self.timed_rows - 1)
        self.interval_ns, self.backfill_ns = interval_ns, backfill_ns
        self.schedule: Schedule | None = None

    def start(self, state: dict | None, ns_per_session: float, realtime_ns: int, now_ns: int, *, stopped: bool) -> None:
        """Resume after `state`'s batch, or start fresh when it is None. `stopped` shifts the
        schedule by the time since that batch, as after a stop; otherwise the replay continues
        where it is. Either way a rate or pace that differs applies from now on."""
        starts = np.fromiter(self.starts.values(), np.int64)
        if state is None:
            segment = Segment(0.0, now_ns - self.backfill_ns, ns_per_session, realtime_ns)
            self.schedule = Schedule(starts, self.last_ns, [segment])
            self.batch_seq, start, emitted_before = 0, 0, 0
        else:
            self.schedule = Schedule(starts, self.last_ns, [Segment(**s) for s in state["segments"]])
            shift = now_ns - state["taken_at"] if stopped else 0
            self.schedule = self.schedule.shifted(shift).changed(now_ns, ns_per_session, realtime_ns)
            self.batch_seq, start = state["batch_seq"] + 1, state["resume_virtual_row"]
            emitted_before = state["emitted_before"] + shift
        self.reader = SourceReader(self.source, self.timed_rows, self.schedule, start)
        self.pending = Pending(self.interval_ns, emitted_before)

    def take(self, now_ns: int, max_rows: int, max_bytes: int) -> tuple[pa.Table, dict] | None:
        """The next due batch as `observations_live` rows, and the state after it."""
        assert self.schedule is not None, "start the replay first"
        # Every row due by `now_ns` is read first: an unread row arrives after `now_ns`.
        for replay_pass, first_row, rows in self.reader.take_until(self.schedule.position_at(now_ns)):
            self.pending.add(replay_rows(rows, replay_pass, first_row, self.starts, self.schedule))
        batch = self.pending.take_due(now_ns - DUE_MARGIN_NS, max_rows, max_bytes)
        if batch is None:
            return None
        rows = live_rows(batch, self.batch_seq)
        pending_row = self.pending.first_virtual_row()
        reader_row = self.reader.next_virtual_row
        state = {
            "batch_seq": self.batch_seq,
            "taken_at": time.time_ns(),
            "segments": [asdict(s) for s in self.schedule.segments],
            "emitted_before": self.pending.emitted_before,
            "resume_virtual_row": reader_row if pending_row is None else min(pending_row, reader_row),
            "replay_pass": self.reader.replay_pass,
            "source_time": self.reader.read_through,
        }
        self.batch_seq += 1
        return rows, state


def parse_duration(text: str) -> int:
    units = {"s": 1, "m": 60, "h": 3600, "d": 86400}
    return int(float(text[:-1]) * units[text[-1]] * 1_000_000_000)


def utc(at: int | None) -> str:
    return "nothing" if at is None else f"{datetime.fromtimestamp(at / 1e9, UTC):%Y-%m-%d %H:%M}"
