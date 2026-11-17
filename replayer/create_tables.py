"""Create `observations_live`, empty, and the Automation that folds its ingested segments.

The table takes the source's schema plus the replay's columns. It is sorted by session and time,
so each fold writes a session's rows together, and keeps a bloom filter on `session_id`, so a
lookup of one session skips the files without it: every file spans the whole range of session
IDs, which min/max statistics cannot rule out. Both are set right after creating the table,
before any rows, because files written earlier never get them.

An existing table and Automation are kept, so this is safe to rerun; `--reset` drops them and
the replayer's resume state first.
"""

from __future__ import annotations

import argparse

import spiral
from spiral.schema_changes import add_bloom_filter, set_ordering

from folds import (
    MIN_INTERVAL_SECONDS,
    automation_name,
    create_fold_automation,
    delete_fold_automation,
    fold_automations,
)
from replayer import ResumeStates
from schema import LIVE_LOOKUP, LIVE_ORDERING, live_schema
from settings import BRANCH, LIVE, SOURCE, add_project_arguments, client, log, root_names


def reset(spiral_client: spiral.Client, project_id: str) -> None:
    delete_fold_automation(spiral_client, project_id, LIVE)
    ResumeStates(project_id).clear()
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


def create_automation(spiral_client: spiral.Client, project_id: str, every: int) -> None:
    if automation_name(LIVE) in fold_automations(spiral_client, project_id):
        log(f"kept the Automation '{automation_name(LIVE)}'")
        return
    head = spiral_client.project(project_id).branch(BRANCH)
    trigger_id = create_fold_automation(spiral_client, project_id, head, LIVE, every)
    log(f"created the Automation '{automation_name(LIVE)}' ({trigger_id}), every {every} s")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    add_project_arguments(parser, source=True)
    parser.add_argument("--fold-every", type=int, default=MIN_INTERVAL_SECONDS, help="seconds between folds")
    parser.add_argument(
        "--reset", action="store_true", help="drop the table, its Automation and the resume state first"
    )
    args = parser.parse_args()
    if args.fold_every < MIN_INTERVAL_SECONDS:
        parser.error(f"--fold-every must be at least {MIN_INTERVAL_SECONDS}")

    spiral_client = client()
    if args.reset:
        reset(spiral_client, args.project)
    create_table(spiral_client, args.project, args.source_project or args.project)
    create_automation(spiral_client, args.project, args.fold_every)


if __name__ == "__main__":
    main()
