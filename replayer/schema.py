"""Schemas of the live tables.

`observations_live` has the source's schema plus `LIVE_COLUMNS`; the other two are fixed here.
Every row of the first two carries the `batch_seq` that ingested it, which is how a restart finds
and removes the rows of a batch that never finished (see `replayer.py`).
"""

from __future__ import annotations

import pyarrow as pa

TS = pa.timestamp("ns")


def _required(name: str, type: pa.DataType) -> pa.Field:
    return pa.field(name, type, nullable=False)


def _optional(name: str, type: pa.DataType) -> pa.Field:
    return pa.field(name, type)


REPLAY_LINEAGE = [
    # Every pass replays each source session again as a new session, with new IDs.
    _required("replay_pass", pa.int64()),
    _optional("source_session_id", pa.string()),
]
BATCH_SEQ = _required("batch_seq", pa.int64())
LIVE_COLUMNS = [*REPLAY_LINEAGE, BATCH_SEQ]
# A session's rows sit together, so a scan for one session reads few files and zones.
LIVE_ORDERING = ["session_id", "observed_time"]


def live_schema(source: pa.Schema) -> pa.Schema:
    return pa.schema([*source, *LIVE_COLUMNS])


SESSION_ACTIVITY = pa.schema(
    [
        _required("tenant_id", pa.string()),
        _required("project_id", pa.string()),
        _required("session_id", pa.string()),
        *REPLAY_LINEAGE,
        _optional("trace_id", pa.string()),
        _optional("parent_session_id", pa.string()),
        _optional("harness", pa.string()),
        BATCH_SEQ,
        _required("minute", pa.int64()),  # epoch minute of first_observed_time
        _required("first_observed_time", TS),
        _required("last_observed_time", TS),
        _required("events", pa.int64()),
        _required("tool_calls", pa.int64()),
        _required("llm_turns", pa.int64()),
        _required("user_prompts", pa.int64()),
        _required("input_tokens", pa.int64()),
        _required("output_tokens", pa.int64()),
        _required("cache_read_tokens", pa.int64()),
        _optional("model", pa.string()),
        _optional("repo_id", pa.string()),
        _optional("ai_title", pa.string()),
        _optional("first_prompt", pa.string()),
    ]
)

REPLAY_PROGRESS = pa.schema(
    [
        BATCH_SEQ,
        _required("ingested_at", TS),  # when the batch's last segment was stored
        _required("rows", pa.int64()),
        _required("sessions", pa.int64()),
        _required("replay_pass", pa.int64()),  # the pass the replay is reading
        _required("source_time", TS),  # original time the replay has read up to in that pass
        _required("sessions_per_minute", pa.float64()),
        _required("realtime_ns", pa.int64()),  # how long each session keeps its original pace
        # The schedule and position a restart resumes from; see replayer.py.
        _required("schedule_wall_anchor", pa.int64()),
        _required("emitted_before", pa.int64()),
        _required("resume_virtual_row", pa.int64()),
    ]
)
