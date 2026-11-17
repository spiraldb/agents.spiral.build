"""Where the scripts run: the Spiral client, the project and the table names they share."""

from __future__ import annotations

import argparse
import os
import time
from collections.abc import Iterator

import spiral
from spiral.services.catalog.wire import CatalogEmpty, CatalogListNamespaceRequest, CatalogNamespaceParent

# The replay source: SWE-chat's sessions in arrival order, and each session's first and last time.
SOURCE = "observations_by_arrival"
WINDOWS = "session_windows"
# The live tables the replayer ingests into.
LIVE = "observations_live"
ACTIVITY = "session_activity_live"
PROGRESS = "replay_progress"
LIVE_TABLES = (LIVE, ACTIVITY, PROGRESS)
# Folds append only to `main`.
BRANCH = "main"


def log(message: str) -> None:
    print(f"[{time.strftime('%H:%M:%S')}] {message}", flush=True)


def client() -> spiral.Client:
    """A client for the stack that `SPIRAL__SERVER__URL` and `SPIRAL__SPFS__URL` name, or for the
    hosted stack the CLI is signed in to when they are unset."""
    api_url = os.environ.get("SPIRAL__SERVER__URL")
    log(f"Spiral API: {api_url or 'the CLI login'}")
    return spiral.Client(api_url=api_url, spfs_url=os.environ.get("SPIRAL__SPFS__URL"))


def add_project_arguments(parser: argparse.ArgumentParser, *, source: bool = False) -> None:
    parser.add_argument(
        "--project",
        default=os.environ.get("AGENT_TRACES_PROJECT"),
        required="AGENT_TRACES_PROJECT" not in os.environ,
        help="the project of the live tables (default: $AGENT_TRACES_PROJECT)",
    )
    if source:
        parser.add_argument(
            "--source-project",
            default=os.environ.get("AGENT_TRACES_SOURCE_PROJECT"),
            help="the project of the replay source, if not --project (default: $AGENT_TRACES_SOURCE_PROJECT)",
        )


def root_names(client: spiral.Client, project: str, commit_id: str) -> Iterator[str]:
    """The names at the root of a project's catalog at a commit."""
    token = None
    while True:
        request = CatalogListNamespaceRequest(
            parent=CatalogNamespaceParent(project_root=CatalogEmpty()), page_token=token
        )
        page = client.catalog.list_namespace(project, commit_id, request)
        for entry in page.entries:
            yield entry.name
        token = page.next_page_token
        if not token:
            return
