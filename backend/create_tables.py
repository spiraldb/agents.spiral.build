"""Create `observations_live`, empty, and the Automations that fold and maintain it.

The table takes the source's schema plus the replay's columns. It is sorted by session and time,
so each fold writes a session's rows together, and keeps a bloom filter on `session_id`, so a
lookup of one session skips the files without it: every file spans the whole range of session
IDs, which min/max statistics cannot rule out. Both are set right after creating the table,
before any rows, because files written earlier never get them.

Each fold appends a file, and every scan pays a request per file, so a maintenance Automation
merges them every `--maintain-every` seconds. An existing table and Automations are kept, so this
is safe to rerun; `--reset` drops them first, and the replayer then starts the replay afresh.
"""

from __future__ import annotations

import argparse

import spiral
from spiral.schema_changes import add_bloom_filter, set_ordering

from automations import (
    FOLD,
    MAINTENANCE,
    MIN_INTERVAL_SECONDS,
    automations,
    create_automation,
    delete_automation,
    fold_name,
    maintenance_name,
)
from schema import LIVE_LOOKUP, LIVE_ORDERING, live_schema
from settings import BRANCH, LIVE, SOURCE, add_project_arguments, client, log, root_names


def reset(spiral_client: spiral.Client, project_id: str) -> None:
    for name in (fold_name(LIVE), maintenance_name(LIVE)):
        delete_automation(spiral_client, project_id, name)
    head = spiral_client.project(project_id).branch(BRANCH)
    if LIVE in set(root_names(spiral_client, project_id, head.commit_id)):
        commit = head.commit(f"Reset the live replay: drop {LIVE}")
        commit.drop_table(head.table(LIVE))
        log(f"dropped {LIVE} in commit {commit.publish().commit_id}")


def create_table(spiral_client: spiral.Client, project_id: str, source_project: str) -> None:
    project = spiral_client.project(project_id)
    head = project.branch(BRANCH)
    if LIVE in set(root_names(spiral_client, project_id, head.commit_id)):
        log(f"kept {LIVE}")
        return
    source = spiral_client.project(source_project).branch(BRANCH).table(SOURCE)
    commit = head.commit(f"Create {LIVE}")
    commit.create_table(LIVE, project.write_table(live_schema(source.schema()).empty_table()))
    log(f"created {LIVE} in commit {commit.publish().commit_id}")
    head = project.branch(BRANCH)
    commit = head.commit(f"Sort {LIVE} by {', '.join(LIVE_ORDERING)} and filter {LIVE_LOOKUP} lookups")
    commit.update_table(head.table(LIVE).alter_schema([set_ordering(LIVE_ORDERING), add_bloom_filter(LIVE_LOOKUP)]))
    log(f"sorted {LIVE} and gave {LIVE_LOOKUP} a bloom filter in commit {commit.publish().commit_id}")


def create_automations(spiral_client: spiral.Client, project_id: str, fold_every: int, maintain_every: int) -> None:
    existing = automations(spiral_client, project_id)
    head = spiral_client.project(project_id).branch(BRANCH)
    for name, spec, every in (
        (fold_name(LIVE), FOLD, fold_every),
        (maintenance_name(LIVE), MAINTENANCE, maintain_every),
    ):
        if name in existing:
            log(f"kept the Automation '{name}'")
            continue
        trigger_id = create_automation(spiral_client, project_id, name, spec, head, LIVE, every)
        log(f"created the Automation '{name}' ({trigger_id}), every {every} s")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    add_project_arguments(parser, source=True)
    parser.add_argument("--fold-every", type=int, default=MIN_INTERVAL_SECONDS, help="seconds between folds")
    parser.add_argument("--maintain-every", type=int, default=900, help="seconds between maintenance runs")
    parser.add_argument("--reset", action="store_true", help="drop the table and its Automations first")
    args = parser.parse_args()
    if min(args.fold_every, args.maintain_every) < MIN_INTERVAL_SECONDS:
        parser.error(f"intervals must be at least {MIN_INTERVAL_SECONDS} s")

    spiral_client = client()
    if args.reset:
        reset(spiral_client, args.project)
    create_table(spiral_client, args.project, args.source_project or args.project)
    create_automations(spiral_client, args.project, args.fold_every, args.maintain_every)


if __name__ == "__main__":
    main()
