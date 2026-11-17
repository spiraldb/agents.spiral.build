"""Create the live tables, empty, and an Automation per table that folds its ingested segments.

`observations_live` takes the source's schema plus the replay's columns, and is sorted by
session and time, so each fold writes a session's rows together. Existing tables and Automations
are kept, so this is safe to rerun; `--reset` drops the three tables and their Automations first.
"""

from __future__ import annotations

import argparse

import spiral
from spiral.schema_changes import set_ordering

from folds import (
    MIN_INTERVAL_SECONDS,
    automation_name,
    create_fold_automation,
    delete_fold_automation,
    fold_automations,
)
from schema import LIVE_ORDERING, REPLAY_PROGRESS, SESSION_ACTIVITY, live_schema
from settings import (
    ACTIVITY,
    BRANCH,
    LIVE,
    LIVE_TABLES,
    PROGRESS,
    SOURCE,
    add_project_arguments,
    client,
    log,
    root_names,
)


def reset(spiral_client: spiral.Client, project_id: str) -> None:
    for name in LIVE_TABLES:
        delete_fold_automation(spiral_client, project_id, name)
    head = spiral_client.project(project_id).branch(BRANCH)
    names = [name for name in LIVE_TABLES if name in set(root_names(spiral_client, project_id, head.commit_id))]
    if names:
        commit = head.commit(f"Reset the live replay: drop {', '.join(names)}")
        for name in names:
            commit.drop_table(head.table(name))
        log(f"dropped {', '.join(names)} in commit {commit.publish().commit_id}")


def create_tables(spiral_client: spiral.Client, project_id: str, source_project: str) -> None:
    project = spiral_client.project(project_id)
    head = project.branch(BRANCH)
    existing = set(root_names(spiral_client, project_id, head.commit_id))
    source = spiral_client.project(source_project).branch(BRANCH).table(SOURCE)
    schemas = {
        LIVE: live_schema(source.schema()),
        ACTIVITY: SESSION_ACTIVITY,
        PROGRESS: REPLAY_PROGRESS,
    }
    missing = {name: schema for name, schema in schemas.items() if name not in existing}
    if missing:
        commit = head.commit(f"Create the live replay tables: {', '.join(missing)}")
        for name, schema in missing.items():
            commit.create_table(name, project.write_table(schema.empty_table()))
        log(f"created {', '.join(missing)} in commit {commit.publish().commit_id}")
    if LIVE in missing:
        head = project.branch(BRANCH)
        commit = head.commit(f"Sort {LIVE} by {', '.join(LIVE_ORDERING)}")
        commit.update_table(head.table(LIVE).alter_schema([set_ordering(LIVE_ORDERING)]))
        log(f"sorted {LIVE} by {', '.join(LIVE_ORDERING)} in commit {commit.publish().commit_id}")


def create_automations(spiral_client: spiral.Client, project_id: str, every: int) -> None:
    head = spiral_client.project(project_id).branch(BRANCH)
    existing = fold_automations(spiral_client, project_id)
    for name in LIVE_TABLES:
        if automation_name(name) in existing:
            log(f"kept the Automation '{automation_name(name)}'")
            continue
        trigger_id = create_fold_automation(spiral_client, project_id, head, name, every)
        log(f"created the Automation '{automation_name(name)}' ({trigger_id}), every {every} s")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    add_project_arguments(parser, source=True)
    parser.add_argument(
        "--fold-every", type=int, default=MIN_INTERVAL_SECONDS, help="seconds between folds of each table"
    )
    parser.add_argument("--reset", action="store_true", help="drop the live tables and their Automations first")
    args = parser.parse_args()
    if args.fold_every < MIN_INTERVAL_SECONDS:
        parser.error(f"--fold-every must be at least {MIN_INTERVAL_SECONDS}")

    spiral_client = client()
    if args.reset:
        reset(spiral_client, args.project)
    create_tables(spiral_client, args.project, args.source_project or args.project)
    create_automations(spiral_client, args.project, args.fold_every)


if __name__ == "__main__":
    main()
