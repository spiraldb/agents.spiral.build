"""PostgreSQL: the replayer's settings, its resume state, and the lease that lets one backend replay.

Each live project has one settings row, one row per batch with the replay's state after it, and
the backend that holds the replay. Migrations are the SQL files in `migrations/`, applied in name
order and recorded in `schema_migrations`.
"""

from __future__ import annotations

import json
import os
import socket
import time
import uuid
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

import psycopg
from psycopg.rows import dict_row
from psycopg_pool import ConnectionPool

MIGRATIONS = Path(__file__).resolve().parent / "migrations"
# Which backend holds a replay, for status; the advisory lock is what keeps it to one.
HOLDER = f"{socket.gethostname()}:{os.getpid()}:{uuid.uuid4().hex[:8]}"
LEASE_RETRY_SECONDS = 5


class MigrationError(Exception):
    pass


def migrate(url: str, mode: str) -> None:
    """`apply` the committed migrations a database lacks, or `verify` that it has exactly them."""
    files = sorted(MIGRATIONS.glob("*.sql"))
    with psycopg.connect(url, autocommit=True) as connection:
        connection.execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (version text PRIMARY KEY,"
            " applied_at timestamptz NOT NULL DEFAULT now())"
        )
        applied = {row[0] for row in connection.execute("SELECT version FROM schema_migrations")}
        names = [file.stem for file in files]
        if unknown := applied - set(names):
            raise MigrationError(f"the database has migrations this release lacks: {sorted(unknown)}")
        missing = [file for file in files if file.stem not in applied]
        if mode == "verify":
            if missing:
                raise MigrationError(f"the database lacks migrations: {[file.stem for file in missing]}")
            return
        for file in missing:
            with connection.transaction():
                connection.execute(file.read_text())
                connection.execute("INSERT INTO schema_migrations (version) VALUES (%s)", (file.stem,))


@dataclass(frozen=True)
class Settings:
    running: bool
    sessions_per_minute: float
    realtime_minutes: float
    revision: int

    @property
    def schedule(self) -> tuple[float, float]:
        """The values the replay's schedule depends on."""
        return self.sessions_per_minute, self.realtime_minutes


class Store:
    def __init__(self, url: str) -> None:
        self.url = url
        self.pool = ConnectionPool(url, min_size=1, max_size=4, kwargs={"autocommit": True}, open=True)

    def close(self) -> None:
        self.pool.close()

    def settings(self, project: str) -> Settings:
        with self.pool.connection() as connection:
            connection.execute(
                "INSERT INTO replayer_settings (project_id) VALUES (%s) ON CONFLICT DO NOTHING", (project,)
            )
            row = connection.execute(
                "SELECT running, sessions_per_minute, realtime_minutes, revision"
                " FROM replayer_settings WHERE project_id = %s",
                (project,),
            ).fetchone()
        return Settings(*row)

    def update_settings(
        self,
        project: str,
        user: str,
        *,
        running: bool | None,
        sessions_per_minute: float | None,
        realtime_minutes: float | None,
    ) -> Settings:
        self.settings(project)
        with self.pool.connection() as connection:
            row = connection.execute(
                "UPDATE replayer_settings SET running = coalesce(%s, running),"
                " sessions_per_minute = coalesce(%s, sessions_per_minute),"
                " realtime_minutes = coalesce(%s, realtime_minutes), revision = revision + 1,"
                " updated_at = now(), updated_by = %s WHERE project_id = %s"
                " RETURNING running, sessions_per_minute, realtime_minutes, revision",
                (running, sessions_per_minute, realtime_minutes, user, project),
            ).fetchone()
        return Settings(*row)

    def state(self, project: str, batch_seq: int) -> dict | None:
        with self.pool.connection() as connection:
            row = connection.execute(
                "SELECT state FROM replayer_batches WHERE project_id = %s AND batch_seq = %s", (project, batch_seq)
            ).fetchone()
        return row[0] if row else None

    def forget_after(self, project: str, batch_seq: int) -> None:
        """Drop the states of batches after `batch_seq`, which never reached the table."""
        with self.pool.connection() as connection:
            connection.execute(
                "DELETE FROM replayer_batches WHERE project_id = %s AND batch_seq > %s", (project, batch_seq)
            )

    def save(self, project: str, state: dict, rows: int) -> None:
        """Record the state after a batch, before the batch is ingested."""
        with self.pool.connection() as connection:
            connection.execute(
                "INSERT INTO replayer_batches (project_id, batch_seq, state, rows, taken_at)"
                " VALUES (%s, %s, %s, %s, to_timestamp(%s / 1e9))"
                " ON CONFLICT (project_id, batch_seq) DO UPDATE SET state = excluded.state, rows = excluded.rows,"
                " taken_at = excluded.taken_at, ingested_at = NULL",
                (project, state["batch_seq"], json.dumps(state), rows, state["taken_at"]),
            )

    def ingested(self, project: str, batch_seq: int) -> None:
        with self.pool.connection() as connection:
            connection.execute(
                "UPDATE replayer_batches SET ingested_at = now() WHERE project_id = %s AND batch_seq = %s",
                (project, batch_seq),
            )
            # Keep a day of batches for status; restarts need only the newest.
            connection.execute(
                "DELETE FROM replayer_batches WHERE project_id = %s AND batch_seq < %s - 10"
                " AND taken_at < now() - interval '1 day'",
                (project, batch_seq),
            )

    def status(self, project: str) -> dict:
        with self.pool.connection() as connection, connection.cursor(row_factory=dict_row) as cursor:
            last = cursor.execute(
                "SELECT batch_seq, rows, ingested_at FROM replayer_batches"
                " WHERE project_id = %s AND ingested_at IS NOT NULL ORDER BY batch_seq DESC LIMIT 1",
                (project,),
            ).fetchone()
            minute = cursor.execute(
                "SELECT coalesce(sum(rows), 0) AS rows FROM replayer_batches"
                " WHERE project_id = %s AND ingested_at > now() - interval '1 minute'",
                (project,),
            ).fetchone()
            holder = cursor.execute(
                "SELECT holder, revision, heartbeat_at, heartbeat_at > now() - interval '30 seconds' AS active"
                " FROM replayer_holders WHERE project_id = %s",
                (project,),
            ).fetchone()
        return {"last_batch": last, "rows_last_minute": minute["rows"], "holder": holder}

    @contextmanager
    def lease(self, project: str, stopping) -> Iterator[Lease | None]:
        """Hold the project's replay lease until the block ends, waiting while another backend
        holds it; None when `stopping()` turned true first. A PostgreSQL session advisory lock is
        released when its connection closes, so a backend that dies gives the lease up."""
        with psycopg.connect(self.url, autocommit=True) as connection:
            key = f"agent-traces:replayer:{project}"
            while not connection.execute("SELECT pg_try_advisory_lock(hashtextextended(%s, 0))", (key,)).fetchone()[0]:
                if stopping():
                    yield None
                    return
                time.sleep(LEASE_RETRY_SECONDS)
            yield Lease(connection, project)


class Lease:
    """A held replay lease. `check` fails once the lock's connection is gone."""

    def __init__(self, connection: psycopg.Connection, project: str) -> None:
        self.connection, self.project = connection, project

    def check(self) -> None:
        self.connection.execute(
            "INSERT INTO replayer_holders (project_id, holder, revision, heartbeat_at) VALUES (%s, %s, %s, now())"
            " ON CONFLICT (project_id) DO UPDATE SET holder = excluded.holder, revision = excluded.revision,"
            " heartbeat_at = excluded.heartbeat_at",
            (self.project, HOLDER, os.environ.get("K_REVISION")),
        )
