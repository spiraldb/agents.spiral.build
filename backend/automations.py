"""The Automations that fold a table's ingested segments on `main` and maintain its files."""

from __future__ import annotations

import time
import uuid

import spiral
from spiral.services.tasks.wire import (
    TasksRunTriggerRequest,
    TasksTaskSpecId,
    TasksTriggerAction,
    TasksTriggerDefinition,
    TasksTriggerSource,
    TasksTriggerSourceInterval,
)

from settings import log

FOLD = TasksTaskSpecId(name="spiral.table.fold", version=1)
MAINTENANCE = TasksTaskSpecId(name="spiral.table.maintenance", version=2)
# The shortest interval an Automation takes.
MIN_INTERVAL_SECONDS = 60


def fold_name(table: str) -> str:
    return f"Fold {table}"


def maintenance_name(table: str) -> str:
    return f"Maintain {table}"


def automations(client: spiral.Client, project: str) -> dict[str, str]:
    """The project's Automations by name, as trigger IDs."""
    return {str(t.definition.name): str(t.trigger_id) for t in client.tasks.list_triggers_items(project)}


def create_automation(
    client: spiral.Client,
    project: str,
    name: str,
    spec: TasksTaskSpecId,
    head: spiral.BranchHead,
    table: str,
    every: int,
) -> str:
    """An Automation that runs `spec` on `table` on `main` every `every` seconds; its trigger ID."""
    definition = TasksTriggerDefinition(
        name=name,
        enabled=True,
        source=TasksTriggerSource(interval=TasksTriggerSourceInterval(every_seconds=every)),
        action=TasksTriggerAction(
            task_spec_id=spec,
            input={
                "readTarget": {"type": "latestOnBranch", "branchId": head.branch_id},
                "tableResourceId": head.table(table).resource_id,
            },
        ),
    )
    return str(client.tasks.create_trigger(project, definition).trigger_id)


def delete_automation(client: spiral.Client, project: str, name: str) -> None:
    trigger_id = automations(client, project).get(name)
    if trigger_id is not None:
        client.tasks.delete_trigger(project, trigger_id)


def drain(client: spiral.Client, project: str, table: str) -> int:
    """Fold `table` until a fold finds nothing to append; return the versions published.

    Nothing else may ingest into the table meanwhile, or this need not end. A fold the
    Automation already runs or holds makes a request wait its turn, and one the overlap policy
    skips is asked again.
    """
    trigger_id = automations(client, project).get(fold_name(table))
    if trigger_id is None:
        raise SystemExit(f"{project} has no Automation '{fold_name(table)}'; run create_tables.py")
    published = 0
    while True:
        request = TasksRunTriggerRequest(request_id=str(uuid.uuid4()))
        task_id = client.tasks.run_trigger(project, trigger_id, request).task_id
        if task_id is None:
            time.sleep(2)
            continue
        versions = len(client.project(project).task(str(task_id)).wait().versions)
        if not versions:
            return published
        published += versions
        log(f"  folded {table}: {versions} version(s)")
