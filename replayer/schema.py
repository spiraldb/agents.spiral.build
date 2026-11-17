"""The schema of `observations_live`: the source's schema plus `LIVE_COLUMNS`.

Every row carries the `batch_seq` that ingested it; the newest one in the table is where a
restart resumes (see `replayer.py`).
"""

from __future__ import annotations

import pyarrow as pa

TS = pa.timestamp("ns")

REPLAY_LINEAGE = [
    # Every pass replays each source session again as a new session, with new IDs.
    pa.field("replay_pass", pa.int64(), nullable=False),
    pa.field("source_session_id", pa.string()),
]
LIVE_COLUMNS = [*REPLAY_LINEAGE, pa.field("batch_seq", pa.int64(), nullable=False)]
# A session's rows sit together, so a scan for one session reads few zones of each file.
LIVE_ORDERING = ["session_id", "observed_time"]
# The column a reader looks sessions up by, which gets a bloom filter.
LIVE_LOOKUP = "session_id"


def live_schema(source: pa.Schema) -> pa.Schema:
    return pa.schema([*source, *LIVE_COLUMNS])
