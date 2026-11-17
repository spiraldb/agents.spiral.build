"""The app's reads of `observations_live`, run with the signed-in user's own credential.

The browser holds no Spiral token, so the backend scans for it. Each route reads one table version
and returns columns as JSON, with times in milliseconds since the epoch.

`/api/live/rows` returns what the table gained since a row ID: every fold gives the rows it
appends row IDs above all earlier rows, so a reader that remembers the newest row ID it read sees
each row once. Within the new rows it returns one aggregate per session, the prompt and title
rows, and the rows of a recent window.
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor

import pyarrow as pa
import pyarrow.compute as pc
import spiral
from fastapi import APIRouter, HTTPException, Request
from spiral import Aggregate, SortKey, Table, TopK, agg
from spiral.expressions import column, eq, gte, literal, or_

from auth import Auth
from config import Config
from settings import BRANCH, LIVE

ROW_ID = "_row_id"
END = 2**64 - 1
MAX_SESSIONS = 100_000


def _plain(table: pa.Table) -> pa.Table:
    """`table` with view-encoded strings and binaries as plain ones, which every kernel takes."""
    fields = []
    for field in table.schema:
        if pa.types.is_string_view(field.type):
            field = field.with_type(pa.string())
        elif pa.types.is_binary_view(field.type):
            field = field.with_type(pa.binary())
        fields.append(field)
    return table.cast(pa.schema(fields))


def _columns(table: pa.Table | None) -> dict:
    """A table as JSON columns, timestamps as milliseconds since the epoch."""
    if table is None:
        return {}
    table = _plain(table)
    columns = {}
    for name, values in zip(table.column_names, table.columns, strict=True):
        if pa.types.is_timestamp(values.type):
            values = pc.divide(values.cast(pa.int64()), 1_000_000)
        columns[name] = values.to_pylist()
    return columns


def _newest_row(table: Table, start: int) -> int | None:
    top = table.scan(
        columns=["batch_seq"],
        row_id_column=ROW_ID,
        row_ids=[(start, END)],
        top_k=TopK(1, [SortKey(ROW_ID, descending=True)]),
    ).to_table()
    return int(top[ROW_ID][0].as_py()) if top.num_rows else None


def _sessions(table: Table, row_ids: list) -> pa.Table:
    projection = {
        "session_id": column("session_id"),
        "replay_pass": column("replay_pass"),
        "source_session_id": column("source_session_id"),
        "parent_session_id": column("parent_session_id"),
        "service_name": column("service_name"),
        "provided_model_name": column("provided_model_name"),
        "repo_id": column("repo_id"),
        "observed_time": column("observed_time"),
        "is_tool": eq(column("type"), literal("TOOL")),
        "is_turn": eq(column("name"), literal("assistant_response")),
        "input_tokens": column("input_tokens"),
        "output_tokens": column("output_tokens"),
    }
    aggregates = {
        "replay_pass": agg.max("replay_pass"),
        "source_session_id": agg.max("source_session_id"),
        "parent_session_id": agg.max("parent_session_id"),
        # A session's rows name one harness, or "unknown", which sorts after every name.
        "harness": agg.min("service_name"),
        "model": agg.max("provided_model_name"),
        "repo_id": agg.max("repo_id"),
        "first_observed_time": agg.min("observed_time"),
        "last_observed_time": agg.max("observed_time"),
        "tool_calls": agg.sum("is_tool"),
        "llm_turns": agg.sum("is_turn"),
        "input_tokens": agg.sum("input_tokens"),
        "output_tokens": agg.sum("output_tokens"),
    }
    scan = table.scan(
        projection=projection,
        row_ids=row_ids,
        aggregate=Aggregate("session_id", aggregates, max_groups=MAX_SESSIONS),
    )
    rows = _plain(scan.to_table())
    # Sessions past the cap fold into one row without a session; it names no session to show.
    return rows.filter(pc.invert(rows["scandal.other"]))


def _texts(table: Table, row_ids: list) -> pa.Table:
    return table.scan(
        columns=["session_id", "session_seq", "name", "prompt_text", "ai_title"],
        filter=or_(eq(column("name"), literal("user_prompt")), eq(column("name"), literal("ai_title"))),
        row_ids=row_ids,
    ).to_table()


def _recent(table: Table, row_ids: list, since_ms: int) -> pa.Table:
    since = literal(since_ms * 1_000_000, pa.timestamp("ns"))
    return table.scan(
        columns=["session_id", "observed_time", "type", "name", "input_tokens", "output_tokens"],
        # The time filter skips older folds' files by their statistics.
        filter=gte(column("observed_time"), since),
        row_ids=row_ids,
        row_id_column=ROW_ID,
    ).to_table()


def router(config: Config, auth: Auth) -> APIRouter:
    routes = APIRouter()
    pool = ThreadPoolExecutor(8)

    def live_table(request: Request) -> Table:
        client = auth.caller(request).client(config)
        try:
            return client.project(config.project).branch(BRANCH).table(LIVE)
        except spiral.SpiralError as error:
            raise HTTPException(404, f"{LIVE} is not readable") from error

    @routes.get("/api/live/rows")
    def live_rows(request: Request, after: int = 0, version: str = "", since_ms: int = 0) -> dict:
        """What `observations_live` gained after row ID `after`, unless its version is `version`."""
        table = live_table(request)
        if table.version_id == version:
            return {"version": version, "unchanged": True}
        newest = _newest_row(table, after)
        if newest is None:
            return {"version": table.version_id, "newestRow": None}
        row_ids = [(after, newest + 1)]
        sessions = pool.submit(_sessions, table, row_ids)
        texts = pool.submit(_texts, table, row_ids)
        recent = pool.submit(_recent, table, row_ids, since_ms)
        return {
            "version": table.version_id,
            "newestRow": newest,
            "sessions": _columns(sessions.result()),
            "texts": _columns(texts.result()),
            "events": _columns(recent.result()),
        }

    @routes.get("/api/sessions/{session_id}/events")
    def session_events(request: Request, session_id: str, after: int = -1) -> dict:
        """One session's rows after row ID `after`; the bloom filter on `session_id` lets the scan
        skip every file without the session."""
        table = live_table(request)
        rows = table.scan(
            columns=["session_seq", "start_time", "type", "name", "provided_model_name", "input", "output"],
            filter=eq(column("session_id"), literal(session_id)),
            row_ids=[(after + 1, END)],
            row_id_column=ROW_ID,
        ).to_table()
        through = pc.max(rows[ROW_ID]).as_py() if rows.num_rows else None
        return {"events": _columns(rows.drop_columns([ROW_ID])), "through": through}

    return routes
