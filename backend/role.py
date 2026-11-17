"""The replayer: a background role of the backend that keeps `observations_live` growing.

It acts as the Application's installation, never as a signed-in user. Only one backend replays a
project at a time: the role holds a PostgreSQL lease, and a second backend waits for it, because
each replayer ingests through a writer of its own and two would store every batch twice.

Every interval it reads its settings. Stopped, it ingests nothing; started again, it resumes with
the schedule shifted by the stop. A new rate or pace applies from the next batch on.

Resuming: the state after batch N is stored before N is ingested. On start the role folds every
segment earlier runs stored, so the table holds every batch that reached it, then resumes from the
state of the newest `batch_seq` in the table and forgets the states of later batches, which
never reached it.
"""

from __future__ import annotations

import threading
import time

import spiral

from automations import drain
from config import Config
from db import Lease, Store
from engine import Replay, ingest, newest_batch
from settings import BRANCH, LIVE, log
from slices import MAX_BYTES, record_batches

RETRY_SECONDS = 30


class ReplayerRole:
    def __init__(self, config: Config, store: Store) -> None:
        self.config, self.store = config, store
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self._run, name="replayer", daemon=True)

    def start(self) -> None:
        self.thread.start()

    def stop(self) -> None:
        """Stop after the current batch."""
        self.stopping.set()
        self.thread.join(timeout=60)

    def _client(self) -> spiral.Client:
        """The Application's client acting as its installation, renewing both credentials."""
        application = spiral.Client(
            api_url=self.config.api_url, auth_url=self.config.auth_url, spfs_url=self.config.spfs_url
        )
        return application.installation(self.config.installation_id)

    def _run(self) -> None:
        while not self.stopping.is_set():
            try:
                with self.store.lease(self.config.project, self.stopping.is_set) as lease:
                    if lease is None:
                        return
                    log(f"replayer: holding the lease for {self.config.project}")
                    self._serve(lease)
            except Exception as error:  # noqa: BLE001 - the role outlives any one failure
                log(f"replayer: {type(error).__name__}: {str(error)[:300]}; retrying in {RETRY_SECONDS} s")
                self.stopping.wait(RETRY_SECONDS)

    def _recover(self, client: spiral.Client) -> dict | None:
        project = self.config.project
        log("replayer: folding what earlier runs ingested")
        drain(client, project, LIVE)
        newest = newest_batch(client.project(project).branch(BRANCH))
        if newest is None:
            self.store.forget_after(project, -1)
            return None
        state = self.store.state(project, newest)
        if state is None:
            raise RuntimeError(
                f"{LIVE} ends at batch {newest}, but the database has no state for it; "
                "run create_tables.py --reset to start the replay again"
            )
        self.store.forget_after(project, newest)
        return state

    def _serve(self, lease: Lease) -> None:
        config, project = self.config, self.config.project
        client = self._client()
        interval_ns = int(config.interval * 1e9)
        replay = Replay(client, config.source_project, interval_ns, config.backfill_ns)
        # One handle for the whole run, so its segments come from one writer, numbered in order.
        table = client.project(project).branch(BRANCH).table(LIVE)
        schema = table.schema()
        state = self._recover(client)
        log(f"replayer: {'resuming after batch ' + str(state['batch_seq']) if state else 'starting afresh'}")
        applied = None  # the schedule settings the replay runs with; None until it (re)starts
        while not self.stopping.is_set():
            tick = time.time()
            lease.check()
            settings = self.store.settings(project)
            if not settings.running:
                applied = None
                self.stopping.wait(config.interval)
                continue
            if settings.schedule != applied:
                replay.start(
                    state,
                    60e9 / settings.sessions_per_minute,
                    int(settings.realtime_minutes * 60e9),
                    time.time_ns(),
                    stopped=applied is None,
                )
                applied = settings.schedule
            while not self.stopping.is_set() and (
                taken := replay.take(time.time_ns(), config.max_batch_rows, MAX_BYTES)
            ):
                rows, next_state = taken
                self.store.save(project, next_state, rows.num_rows)
                started = time.time()
                segment = ingest(table, record_batches(rows.cast(schema)))
                self.store.ingested(project, next_state["batch_seq"])
                state = next_state
                log(
                    f"replayer: batch {state['batch_seq']}: {rows.num_rows:,} rows in pass {state['replay_pass']},"
                    f" ingested in {time.time() - started:.2f}s (segment {segment.sequence} of writer"
                    f" {segment.writer[:13]})"
                )
            self.stopping.wait(max(0.0, config.interval - (time.time() - tick)))
